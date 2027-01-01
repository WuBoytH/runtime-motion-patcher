#![allow(improper_ctypes)]
#![allow(improper_ctypes_definitions)]
use std::{
    collections::{BTreeMap, HashMap},
    ffi::{c_char, CString},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

use hash40::Hash40;
use motion_lib::mlist::MList;
use motion_patch::{MotionMapExt, MotionPatch};
use once_cell::sync::Lazy;
use parking_lot::RwLock;
use walkdir::WalkDir;

extern "C" {
    fn arcrop_register_event_callback(ty: u32, callback: extern "C" fn(u32));
    fn arcrop_register_callback(
        hash: Hash40,
        length: usize,
        cb: extern "C" fn(Hash40, *mut u8, usize, &mut usize) -> bool,
    ) -> bool;
    fn arcrop_load_file(hash: Hash40, buf: *mut u8, buf_len: usize, out_size: &mut usize) -> bool;
    fn arcrop_get_decompressed_size(hash: Hash40, out_size: &mut usize) -> bool;
    fn initial_loading(ctx: &skyline::hooks::InlineCtx);
}

static MAP: Lazy<RwLock<HashMap<Hash40, Arc<PathBuf>>>> = Lazy::new(|| RwLock::new(HashMap::new()));
static DATA_MAP: Lazy<RwLock<HashMap<Hash40, Arc<MList>>>> =
    Lazy::new(|| RwLock::new(HashMap::new()));
/// Map of slots with their own moveset and the motions that should be patched.
/// Slots without their own moveset aren't in this map, so they
/// get the whole patch. Slots in this map are never in `DATA_MAP`.
static MOVESET_MOTIONS: Lazy<RwLock<HashMap<Hash40, Vec<Hash40>>>> = Lazy::new(|| RwLock::new(HashMap::new()));

/// Map of dionysus-based fighters' motion lists to the c00 list of the vanilla fighter they're based on.
static BASE_LISTS: Lazy<RwLock<HashMap<Hash40, (Hash40, Arc<MList>)>>> = Lazy::new(|| RwLock::new(HashMap::new()));

/// Motions that should be patched even in slots with their own moveset, unless
/// the moveset's version of the motion differs from vanilla c00.
static mut SHARED_MOTIONS: &[&str] = &[];

/// Used when the vanilla size of a motion list cannot be looked up, e.g. a costume slot that only exists in mods.
/// The largest vanilla motion list is well under this.
const FALLBACK_BASE_SIZE: usize = 0x20000;
/// Fixed headroom on top of the computed bound.
const SIZE_SLACK: usize = 0x100;

/// Upper bound on how many bytes applying `patch` can add to a motion list.
///
/// A patch entry touches at most one motion, so the worst case is a brand new motion carrying everything the
/// patch specifies: name and game script hashes, flags, blend frames, animation count, section size, up to three
/// animations (hash plus one byte each), alignment padding, the scripts and the extra block.
fn patch_growth(patch: &BTreeMap<Hash40, MotionPatch>) -> usize {
    patch
        .values()
        .filter(|entry| !entry.remove)
        .map(|entry| {
            const FIXED: usize = 8 + 8 + 2 + 1 + 1 + 4 + 3 + 4;
            const ANIMATIONS: usize = 3 * 9;
            let scripts = entry.scripts.as_ref().map_or(0, |s| s.len()) * 8;
            FIXED + ANIMATIONS + scripts
        })
        .sum()
}

fn vanilla_size(hash: Hash40) -> Option<usize> {
    let mut size = 0usize;
    unsafe { arcrop_get_decompressed_size(hash, &mut size) }.then_some(size).filter(|s| *s != 0)
}

/// Buffer the game must reserve for the motion list at `hash`. When caching is on every costume
/// without its own moveset is served from the patched c00 list, so the c00 vanilla size is taken
/// into account as well. For a slot with its own moveset, `c00_size` is the larger of the c00 size
/// and the size of the slot's own list.
fn buffer_size_for(hash: Hash40, c00_size: Option<usize>, growth: usize) -> usize {
    let base = vanilla_size(hash)
        .or(c00_size)
        .unwrap_or(FALLBACK_BASE_SIZE)
        .max(c00_size.unwrap_or(0));
    (base + growth + SIZE_SLACK).next_multiple_of(0x10)
}

fn check_only_body(path: &str) {
    let root = Path::new(path);
    if !root.exists() {
        return;
    }

    for entry in WalkDir::new(root).min_depth(1).max_depth(1) {
        let Ok(entry) = entry else {
            continue;
        };

        let target_path = entry.path().join("motion/body/motion_patch.yaml");
        if !target_path.exists() {
            continue;
        }

        install_for_all_costumes(target_path);
    }
}

fn check_all(path: &str) {
    let root = Path::new(path);
    if !root.exists() {
        return;
    }

    for entry in WalkDir::new(root).min_depth(1).max_depth(1) {
        let Ok(entry) = entry else {
            continue;
        };

        for entry in WalkDir::new(entry.path().join("motion"))
            .min_depth(1)
            .max_depth(1)
        {
            let Ok(entry) = entry else {
                continue;
            };

            if !entry.file_type().is_dir() {
                continue;
            }

            let target_path = entry.path().join("motion_patch.yaml");
            if !target_path.exists() {
                continue;
            }

            install_for_all_costumes(target_path);
        }
    }
}

fn dionysus_symbol(name: &'static [u8]) -> Option<usize> {
    let mut address = 0usize;
    let result = unsafe { skyline::nn::ro::LookupSymbol(&mut address, name.as_ptr() as _) };
    (result == 0 && address != 0).then_some(address)
}

/// dionysus-based fighters have their own folders with no patches,
/// so check for them and apply the patch of the fighter they're based on.
fn check_custom_fighters(path: &str) {
    let (Some(kind_by_name), Some(base_kind)) = (
        dionysus_symbol(b"clone_engine_fighter_kind_by_name_v1\0"),
        dionysus_symbol(b"clone_engine_get_base_kind\0"),
    ) else {
        return;
    };
    let kind_by_name: unsafe extern "C" fn(*const c_char) -> i32 = unsafe { std::mem::transmute(kind_by_name) };
    let base_kind: extern "C" fn(i32) -> i32 = unsafe { std::mem::transmute(base_kind) };

    let mut patches = HashMap::new();
    let mut custom_fighters = Vec::new();
    for entry in WalkDir::new(path).min_depth(1).max_depth(1) {
        let Ok(entry) = entry else {
            continue;
        };
        let Some(name) = entry.file_name().to_str().and_then(|name| CString::new(name).ok()) else {
            continue;
        };

        let kind = unsafe { kind_by_name(name.as_ptr()) };
        let body = entry.path().join("motion/body");
        let patch = body.join("motion_patch.yaml");
        if patch.exists() {
            patches.insert(kind, Arc::new(patch));
        } else if body.exists() && base_kind(kind) >= 0 {
            custom_fighters.push((base_kind(kind), body));
        }
    }

    for (base, body) in custom_fighters {
        if let Some(patch) = patches.get(&base) {
            install_for_custom_fighter(patch, &body);
        }
    }
}

fn install_for_custom_fighter(patch: &Arc<PathBuf>, body: &Path) {
    let c00_path = patch.parent().unwrap().strip_prefix("mods:/").unwrap().join("c00/motion_list.bin");
    let c00_hash = Hash40::new(c00_path.to_str().unwrap());
    let cached = DATA_MAP.read().get(&c00_hash).cloned();
    let Some(c00) = cached.or_else(|| motion_lib::open(Path::new("arc:/").join(&c00_path)).ok().map(Arc::new)) else {
        return;
    };
    // Leave room for the motions that other plugins added to the base fighter
    let growth = growth_for(patch) + vanilla_size(c00_hash).unwrap_or(FALLBACK_BASE_SIZE);

    for entry in WalkDir::new(body).min_depth(1).max_depth(1) {
        let Ok(entry) = entry else {
            continue;
        };

        let mlist_path = entry.path().join("motion_list.bin");
        if let Ok(own) = motion_lib::open(&mlist_path) {
            let hash = Hash40::new(mlist_path.to_str().unwrap().strip_prefix("mods:/").unwrap());
            BASE_LISTS.write().insert(hash, (c00_hash, c00.clone()));
            install_moveset_slot(&mut MAP.write(), patch, &mlist_path, &own, &c00, None, growth);
        }
    }
}

/// Leaves the slot with its own motion list and only patches the shared motions that the mod hasn't changed.
fn install_moveset_slot(
    map: &mut HashMap<Hash40, Arc<PathBuf>>,
    patch: &Arc<PathBuf>,
    mlist_path: &Path,
    own: &MList,
    c00: &MList,
    c00_size: Option<usize>,
    growth: usize,
) {
    let hash = Hash40::new(mlist_path.to_str().unwrap().strip_prefix("mods:/").unwrap());
    let motions: Vec<Hash40> = unsafe { SHARED_MOTIONS }
        .iter()
        .map(|name| Hash40::new(name))
        .filter(|motion| own.list.get(motion) == c00.list.get(motion))
        .collect();
    println!(
        "[runtime-motion-patcher] {} has its own motions, only patching {} shared ones",
        mlist_path.display(),
        motions.len()
    );
    let own_size = std::fs::read(mlist_path).ok().map(|file| file.len());

    map.insert(hash, patch.clone());
    MOVESET_MOTIONS.write().insert(hash, motions);
    unsafe {
        arcrop_register_callback(hash, buffer_size_for(hash, c00_size.max(own_size), growth), callback);
    }
}

fn growth_for(path: &Path) -> usize {
    match std::fs::read_to_string(path) {
        Ok(yaml) => match serde_yaml::from_str::<BTreeMap<Hash40, MotionPatch>>(&yaml) {
            Ok(patch) => patch_growth(&patch),
            Err(err) => {
                println!("[runtime-motion-patcher] Could not parse {}: {}", path.display(), err);
                FALLBACK_BASE_SIZE
            }
        },
        Err(err) => {
            println!("[runtime-motion-patcher] Could not read {}: {}", path.display(), err);
            FALLBACK_BASE_SIZE
        }
    }
}

fn install_for_all_costumes(path: PathBuf) {
    let mut map = MAP.write();
    let mut data_map = DATA_MAP.write();

    let path = Arc::new(path);
    let parent = path.parent().unwrap();

    let mut data: Option<Arc<MList>> = None;

    let defaults = ["c00", "c01", "c02", "c03", "c04", "c05", "c06", "c07"];

    // Reserve only what the patched list can actually grow to instead of a flat 5 MiB per costume: the game
    // allocates the registered size for every motion list it loads, and a match can load a dozen of them.
    let growth = growth_for(&path);
    let c00_size = {
        let c00 = parent.join("c00").join("motion_list.bin");
        vanilla_size(Hash40::new(c00.to_str().unwrap().strip_prefix("mods:/").unwrap()))
    };

    for name in defaults.iter() {
        let entry = parent.join(name);
        let mlist_path = entry.join("motion_list.bin");
        let hash = Hash40::new(mlist_path.to_str().unwrap().strip_prefix("mods:/").unwrap());

        map.insert(hash, path.clone());
        unsafe {
            arcrop_register_callback(hash, buffer_size_for(hash, c00_size, growth), callback);

            if USE_CACHE {
                let data = if let Some(data) = data.as_ref() {
                    data.clone()
                } else {
                    let motion_list = motion_lib::open(
                        Path::new("arc:/")
                            .join(parent.strip_prefix("mods:/").unwrap())
                            .join("c00/motion_list.bin"),
                    )
                    .unwrap();

                    let arc = Arc::new(motion_list);
                    data = Some(arc.clone());
                    arc
                };

                data_map.insert(hash, data);
            }
        }
    }

    let c00_list = data.clone().or_else(|| {
        let c00 = Path::new("arc:/")
            .join(parent.strip_prefix("mods:/").unwrap())
            .join("c00/motion_list.bin");
        motion_lib::open(c00).ok().map(Arc::new)
    });

    for entry in WalkDir::new(parent).min_depth(1).max_depth(1) {
        let Ok(entry) = entry else {
            continue;
        };

        if !entry.file_type().is_dir() {
            continue;
        }

        if defaults.contains(&entry.file_name().to_str().unwrap()) {
            continue;
        }

        let mlist_path = entry.path().join("motion_list.bin");

        let hash = Hash40::new(mlist_path.to_str().unwrap().strip_prefix("mods:/").unwrap());

        if let (Ok(own), Some(c00)) = (motion_lib::open(&mlist_path), c00_list.as_ref()) {
            if own.list != c00.list {
                install_moveset_slot(&mut map, &path, &mlist_path, &own, c00, c00_size, growth);
                continue;
            }
        }

        map.insert(hash, path.clone());
        unsafe {
            arcrop_register_callback(hash, buffer_size_for(hash, c00_size, growth), callback);

            if USE_CACHE {
                let data = if let Some(data) = data.as_ref() {
                    data.clone()
                } else {
                    let motion_list = motion_lib::open(
                        Path::new("arc:/")
                            .join(parent.strip_prefix("mods:/").unwrap())
                            .join("c00/motion_list.bin"),
                    )
                    .unwrap();

                    let arc = Arc::new(motion_list);
                    data = Some(arc.clone());
                    arc
                };

                data_map.insert(hash, data);
            }
        }
    }
}

/// Other plugins can add motions through their own callbacks.
fn add_missing_motions(source: &mut MList, loaded: MList) {
    for (motion, data) in loaded.list {
        source.list.entry(motion).or_insert(data);
    }
}

/// Motions that other plugins added to a base fighter's list.
unsafe fn motions_added_to_base(base: Hash40, c00: &MList) -> Option<MList> {
    let mut data = vec![0u8; vanilla_size(base).unwrap_or(FALLBACK_BASE_SIZE)];
    let mut size = 0usize;
    if !arcrop_load_file(base, data.as_mut_ptr(), data.len(), &mut size) {
        return None;
    }
    let mut loaded = motion_lib::read_stream(&mut std::io::Cursor::new(&data[..size])).ok()?;
    loaded.list.retain(|motion, _| !c00.list.contains_key(motion));
    Some(loaded)
}

extern "C" fn callback(hash: Hash40, ptr: *mut u8, size: usize, out_size: &mut usize) -> bool {
    static RECURSION_GUARD: AtomicBool = AtomicBool::new(false);
    if RECURSION_GUARD.swap(true, Ordering::SeqCst) {
        // Returning false would make arcropolis skip the other plugins' callbacks too
        return unsafe { arcrop_load_file(hash, ptr, size, out_size) };
    }

    unsafe {
        let time = std::time::Instant::now();
        let mut source = if let Some(cached) = (*DATA_MAP.data_ptr()).get(&hash).cloned() {
            let mut source = (*cached).clone();
            let mut loaded_size = 0usize;
            let loaded = arcrop_load_file(hash, ptr, size, &mut loaded_size)
                .then(|| std::slice::from_raw_parts(ptr, loaded_size))
                .and_then(|data| motion_lib::read_stream(&mut std::io::Cursor::new(data)).ok());
            match loaded {
                Some(loaded) => add_missing_motions(&mut source, loaded),
                None => println!("[runtime-motion-patcher] Could not load {}, motions added by other plugins will be missing", hash),
            }
            source
        } else {
            let mut base_out_size = 0usize;

            if !arcrop_load_file(hash, ptr, size, &mut base_out_size) {
                panic!("No vanilla file to load");
            }
            println!("Loading original took {}s", time.elapsed().as_secs_f32());

            let source = if (*MOVESET_MOTIONS.data_ptr()).contains_key(&hash) {
                let loaded = std::slice::from_raw_parts(ptr, base_out_size);
                motion_lib::read_stream(&mut std::io::Cursor::new(loaded)).unwrap()
            } else {
                motion_lib::open(format!("arc:/{hash}")).unwrap()
            };
            println!("Parsing original took {}s", time.elapsed().as_secs_f32());
            source
        };

        if let Some((base, c00)) = (*BASE_LISTS.data_ptr()).get(&hash) {
            match motions_added_to_base(*base, c00) {
                Some(added) => add_missing_motions(&mut source, added),
                None => println!("[runtime-motion-patcher] Could not load {}, motions added by other plugins will be missing from {}", base, hash),
            }
        }

        let Some(path) = (*MAP.data_ptr()).get(&hash).cloned() else {
            RECURSION_GUARD.store(false, Ordering::SeqCst);
            return false;
        };
        let mut patch: BTreeMap<Hash40, MotionPatch> =
            serde_yaml::from_str(std::fs::read_to_string(path.as_path()).unwrap().as_str())
                .unwrap();
        if let Some(motions) = (*MOVESET_MOTIONS.data_ptr()).get(&hash) {
            patch.retain(|motion, _| motions.contains(motion));
        }
        patch.apply(&mut source);

        let mut data = std::io::Cursor::new(vec![]);
        motion_lib::write_stream(&mut data, &source).unwrap();
        println!("Writing new took {}s", time.elapsed().as_secs_f32());
        let data = data.into_inner();
        if data.len() > size {
            panic!(
                "Patched motion list {} is {:#x} bytes but only {:#x} were reserved",
                hash,
                data.len(),
                size
            );
        }

        let slice = std::slice::from_raw_parts_mut(ptr, data.len());
        slice[..data.len()].copy_from_slice(&data);
        *out_size = data.len();
    }

    RECURSION_GUARD.store(false, Ordering::SeqCst);
    true
}

static mut USE_CACHE: bool = false;

#[skyline::hook(replace = initial_loading)]
unsafe fn init_loading_hook(ctx: &skyline::hooks::InlineCtx) {
    call_original!(ctx);
    for entry in walkdir::WalkDir::new("mods:/") {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }

        if entry.path().file_name().unwrap().to_str().unwrap() == "motion_patch.yaml" {
            install_for_all_costumes(entry.path().to_path_buf());
        }
    }
}

extern "C" fn on_mod_fs_init(_: u32) {
    for entry in walkdir::WalkDir::new("mods:/") {
        let Ok(entry) = entry else {
            continue;
        };
        if !entry.file_type().is_file() {
            continue;
        }

        if entry.path().file_name().unwrap().to_str().unwrap() == "motion_patch.yaml" {
            install_for_all_costumes(entry.path().to_path_buf());
        }
    }
}

pub fn run(cache: bool, shared_motions: &'static [&'static str]) {
    unsafe {
        USE_CACHE = cache;
        SHARED_MOTIONS = shared_motions;
    }

    check_only_body("mods:/assist");
    check_only_body("mods:/boss");
    check_only_body("mods:/item");
    check_all("mods:/fighter");
    check_custom_fighters("mods:/fighter");
}

pub fn install(cache: bool, shared_motions: &'static [&'static str]) {
    unsafe {
        USE_CACHE = cache;
        SHARED_MOTIONS = shared_motions;
        arcrop_register_event_callback(1, on_mod_fs_init);
    }
}
