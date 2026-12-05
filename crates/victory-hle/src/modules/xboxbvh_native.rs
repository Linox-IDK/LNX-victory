//! `XboxBvhBuilder.dll`: the console's ray-tracing structure builder, a
//! C++ class the title creates on its device and calls with D3D12's
//! structure descriptions (plus Xbox batching). With `VICTORY_BVH_CENSUS=1`
//! (local, off by default) the title's imports of it are bound to the
//! functions here ([`Interpose`]), which note what the title asks for and
//! call the title's own DLL for everything: a census of the builds, for a
//! native builder (the card's own DXR builds in place of the 35 translated
//! stages). Without the switch the imports are bound as before.
//!
//! The members are called through the import table with `this` first, the
//! Microsoft x64 convention for a member function, as for any function.
#![allow(non_snake_case)]
// Title code calls these through its import table.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

use victory_loader::{ImportResolver, Provenance, Resolution};
use victory_pe::ImportSymbol;

/// The DLL the title imports the builder from.
pub const BUILDER_DLL: &str = "XboxBvhBuilder.dll";

/// The members the title imports (ordinals 0, 1, 3, 4, 6, 7, 10), by their
/// decorated names.
const NAMES: [&str; 7] = [
    "??0XboxBvhBuilder@@QEAA@PEAUID3D12Device11@@_N@Z",
    "??1XboxBvhBuilder@@QEAA@XZ",
    "?BuildRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList6@@IPEBUD3D12XBOX_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_BATCHED_DESC2@@@Z",
    "?CopyRaytracingAccelerationStructure@XboxBvhBuilder@@QEAAXPEAUID3D12GraphicsCommandList4@@_K1W4D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE@@@Z",
    "?GetRaytracingAccelerationStructurePrebuildInfo@XboxBvhBuilder@@QEAAXPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS@@PEBUD3D12XBOX_XDXR_STREAM_DESC@@PEAUD3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO@@@Z",
    "?RehydrateRaytracingAccelerationStructureBatched2X@XboxBvhBuilder@@QEAAJPEAUID3D12GraphicsCommandList8@@IPEBUD3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC@@PEB_K@Z",
    "?Set64BitMortonCodes@XboxBvhBuilder@@QEAAX_N@Z",
];
static ORIGINALS: [AtomicUsize; 7] = [const { AtomicUsize::new(0) }; 7];

fn census() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_CENSUS").is_some_and(|v| v == "1"))
}

/// Binds the title's imports of the builder to ours with
/// `VICTORY_BVH_CENSUS=1`; everything else as `inner` binds it.
pub struct Interpose<'a> {
    pub inner: &'a dyn ImportResolver,
}

impl ImportResolver for Interpose<'_> {
    fn resolve(&self, dll: &str, symbol: &ImportSymbol) -> Resolution {
        let found = self.inner.resolve(dll, symbol);
        if !dll.eq_ignore_ascii_case(BUILDER_DLL) || !(census() || victory_gpu::native_rt::on()) {
            return found;
        }
        match (&found, symbol) {
            (&Resolution::Found { address, .. }, ImportSymbol::Name { name, .. }) => match interpose(name, address) {
                Some(ours) => Resolution::Found { address: ours, provenance: Provenance::Hle },
                None => found,
            },
            _ => found,
        }
    }
}

/// Keeps `original` as the title's `name` and gives ours, if we have one.
fn interpose(name: &str, original: usize) -> Option<usize> {
    let i = NAMES.iter().position(|n| *n == name)?;
    ORIGINALS[i].store(original, Relaxed);
    let ours = [
        made as *const () as usize,
        dropped as *const () as usize,
        build_batched as *const () as usize,
        copy as *const () as usize,
        prebuild as *const () as usize,
        rehydrate_batched as *const () as usize,
        morton64 as *const () as usize,
    ];
    tracing::info!(name, "the structure builder's member is ours (VICTORY_BVH_CENSUS)");
    Some(ours[i])
}

fn original(i: usize) -> usize {
    ORIGINALS[i].load(Relaxed)
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Inputs {
    kind: u32,
    flags: u32,
    count: u32,
    layout: u32,
    /// Instances' GPU address (top level), or the geometry descriptions
    /// (an array, or an array of pointers: `layout`).
    descs: u64,
}

/// `D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct BuildDesc {
    dest: u64,
    inputs: Inputs,
    source: u64,
    scratch: u64,
}

/// `D3D12_RAYTRACING_GEOMETRY_DESC` (triangles; procedural boxes share the
/// first fields).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Geometry {
    kind: u32,
    flags: u32,
    transform: u64,
    index_format: u32,
    vertex_format: u32,
    index_count: u32,
    vertex_count: u32,
    index_buffer: u64,
    vertex_start: u64,
    vertex_stride: u64,
}

/// `D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct Prebuild {
    result: u64,
    scratch: u64,
    update_scratch: u64,
}

/// What the title asked for, since the start.
#[derive(Default, Debug)]
struct Census {
    builders: u64,
    batched_calls: u64,
    batched_items: u64,
    rehydrate_calls: u64,
    rehydrate_items: u64,
    copies: u64,
    copy_modes: [u64; 4],
    /// Per kind (0 top level, 1 bottom level): prebuild asks, their
    /// descriptions (instances or geometries), triangles, boxes, updates,
    /// result bytes.
    asks: [u64; 2],
    descs: [u64; 2],
    triangles: [u64; 2],
    boxes: [u64; 2],
    updates: [u64; 2],
    result_bytes: [u64; 2],
    /// Vertex and index formats seen (DXGI numbers).
    formats: std::collections::BTreeMap<(u32, u32), u64>,
    flags_seen: std::collections::BTreeMap<u32, u64>,
    dumped_batched: u32,
    /// Structure addresses the title built or rehydrated (bottom level).
    bottoms: std::collections::HashSet<u64>,
    /// Top-level builds looked at; their instances; those naming a bottom
    /// structure built or rehydrated before; those naming another; those
    /// that could not be read.
    tops_seen: u64,
    instances_read: u64,
    instances_known: u64,
    instances_unknown: u64,
    instances_unread: u64,
    dumped_instances: u32,
    last_said: Option<std::time::Instant>,
}

static CENSUS: Mutex<Option<Census>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut Census) -> T) -> T {
    let mut c = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
    let c = c.get_or_insert_with(Census::default);
    let out = f(c);
    let due = c.last_said.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(10));
    if due {
        c.last_said = Some(std::time::Instant::now());
        tracing::info!(
            "structure builder census (VICTORY_BVH_CENSUS): builders {}; batched builds {} calls {} items; rehydrates {} calls {} items; copies {} (modes {:?}); \
             top level: {} asks, {} instances, {} updates, {} MB results; bottom level: {} asks, {} geometries, {} triangles, {} boxes, {} updates, {} MB results; \
             formats (vertex, index) {:?}; flags {:?}; top-level instances read at the build call: {} in {} builds, {} name a known bottom structure, {} another, {} unreadable",
            c.builders,
            c.batched_calls,
            c.batched_items,
            c.rehydrate_calls,
            c.rehydrate_items,
            c.copies,
            c.copy_modes,
            c.asks[0],
            c.descs[0],
            c.updates[0],
            c.result_bytes[0] >> 20,
            c.asks[1],
            c.descs[1],
            c.triangles[1],
            c.boxes[1],
            c.updates[1],
            c.result_bytes[1] >> 20,
            c.formats,
            c.flags_seen,
            c.instances_read,
            c.tops_seen,
            c.instances_known,
            c.instances_unknown,
            c.instances_unread,
        );
    }
    out
}

/// Notes one set of inputs (top or bottom level) as a build asks for it.
///
/// # Safety
/// `inputs` points at the title's description, and its geometry
/// descriptions are in the title's memory as it says.
unsafe fn note_inputs(c: &mut Census, inputs: &Inputs) {
    const PERFORM_UPDATE: u32 = 0x20;
    let k = (inputs.kind as usize).min(1);
    c.asks[k] += 1;
    c.descs[k] += u64::from(inputs.count);
    *c.flags_seen.entry(inputs.flags).or_default() += 1;
    if inputs.flags & PERFORM_UPDATE != 0 {
        c.updates[k] += 1;
    }
    if inputs.kind != 1 || inputs.descs == 0 || inputs.count > 1 << 20 {
        return;
    }
    for i in 0..inputs.count as usize {
        // SAFETY: as the caller says; an array of pointers when `layout` is 1.
        let g: Geometry = unsafe {
            if inputs.layout == 1 {
                let p = *(inputs.descs as *const *const Geometry).add(i);
                if p.is_null() {
                    continue;
                }
                *p
            } else {
                *(inputs.descs as *const Geometry).add(i)
            }
        };
        if g.kind == 0 {
            let n = if g.index_count > 0 { g.index_count } else { g.vertex_count };
            c.triangles[1] += u64::from(n / 3);
            *c.formats.entry((g.vertex_format, g.index_format)).or_default() += 1;
        } else {
            // Boxes: their count where triangles keep the transform.
            c.boxes[1] += g.transform;
        }
    }
}

/// The native build (`victory_gpu::native_rt`) of a title build description,
/// its geometries or instances read from title memory now.
fn native_build(d: &BuildDesc) -> Option<victory_gpu::native_rt::Build> {
    use victory_gpu::native_rt::{Build, Geometry as G};
    if d.inputs.kind == 0 {
        let n = d.inputs.count.min(1 << 16) as usize;
        let instances = if n == 0 { Vec::new() } else { read(d.inputs.descs, n * 64)? };
        return Some(Build::Top { dest: d.dest, flags: d.inputs.flags, instances, source: d.inputs.descs });
    }
    if d.inputs.descs == 0 || d.inputs.count > 1 << 16 {
        return None;
    }
    let mut geometries = Vec::with_capacity(d.inputs.count as usize);
    for i in 0..d.inputs.count as usize {
        // SAFETY: the title's geometry descriptions, as its call says (an
        // array, or an array of pointers with layout 1).
        let g: Geometry = unsafe {
            if d.inputs.layout == 1 {
                let p = *(d.inputs.descs as *const *const Geometry).add(i);
                if p.is_null() {
                    return None;
                }
                *p
            } else {
                *(d.inputs.descs as *const Geometry).add(i)
            }
        };
        geometries.push(G {
            kind: g.kind,
            flags: g.flags,
            transform: g.transform,
            index_format: g.index_format,
            vertex_format: g.vertex_format,
            index_count: g.index_count,
            vertex_count: g.vertex_count,
            index_buffer: g.index_buffer,
            vertex_start: g.vertex_start,
            vertex_stride: g.vertex_stride,
        });
    }
    Some(Build::Bottom { dest: d.dest, flags: d.inputs.flags, geometries })
}

/// A batched build's item: a build description and 32 bytes of the Xbox's.
const ITEM: usize = 80;

/// Reads `len` bytes of the title's memory at `at`, if they are there.
fn read(at: u64, len: usize) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut out = vec![0u8; len];
    let mut got = 0usize;
    // SAFETY: a read of our own process into `out`, which holds `len` bytes.
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const c_void, out.as_mut_ptr().cast(), len, &mut got) };
    (ok != 0 && got == len).then_some(out)
}

/// A top-level build: its instances (`D3D12_RAYTRACING_INSTANCE_DESC`, 64
/// bytes, the bottom structure's address at byte 56), as they are in title
/// memory at the call: do they name bottom structures the title built?
fn note_top(c: &mut Census, d: &BuildDesc) {
    c.tops_seen += 1;
    let n = d.inputs.count.min(1 << 16) as usize;
    let Some(bytes) = read(d.inputs.descs, n * 64) else {
        c.instances_unread += n as u64;
        return;
    };
    c.instances_read += n as u64;
    for i in 0..n {
        let at = u64::from_le_bytes(bytes[i * 64 + 56..i * 64 + 64].try_into().unwrap_or_default());
        if c.bottoms.contains(&at) {
            c.instances_known += 1;
        } else {
            c.instances_unknown += 1;
        }
    }
    if c.dumped_instances < 3 && n > 0 {
        c.dumped_instances += 1;
        let first = &bytes[..(2 * 64).min(bytes.len())];
        let words: Vec<String> = first.chunks(8).map(|w| w.iter().rev().map(|b| format!("{b:02x}")).collect()).collect();
        tracing::info!(n, at = format_args!("{:#x}", d.inputs.descs), "structure builder: a top-level build's first two instances, as 64-bit words: {}", words.join(" "));
    }
}

extern "C" fn made(this: *mut c_void, device: *mut c_void, flag: bool) -> *mut c_void {
    with(|c| c.builders += 1);
    tracing::info!(flag, "structure builder made (VICTORY_BVH_CENSUS)");
    // SAFETY: the title's own member, as it would have called it.
    let f: extern "C" fn(*mut c_void, *mut c_void, bool) -> *mut c_void = unsafe { std::mem::transmute(original(0)) };
    f(this, device, flag)
}

extern "C" fn dropped(this: *mut c_void) {
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void) = unsafe { std::mem::transmute(original(1)) };
    f(this)
}

/// Whether the console's builder does its own work (local; `VICTORY_BVH_CONSOLE=0`, a
/// measurement: only our native structures are built, the console's stay as they were, and
/// whatever still walks them walks those).
fn console_builds() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_BVH_CONSOLE").map_or(true, |v| v.trim() != "0");
        if !on {
            tracing::warn!("VICTORY_BVH_CONSOLE=0: the console's structure builder does nothing (a measurement)");
        }
        on
    })
}

extern "C" fn build_batched(this: *mut c_void, list: *mut c_void, count: u32, descs: *const u8) {
    with(|c| {
        c.batched_calls += 1;
        c.batched_items += u64::from(count);
        // The batched description is the Xbox's own: its first bytes, a few
        // times, to read its layout from.
        if c.dumped_batched < 4 && !descs.is_null() && count > 0 {
            c.dumped_batched += 1;
            // SAFETY: the title's description; 256 bytes lie in its memory
            // (a description holds at least a build's).
            let bytes = unsafe { std::slice::from_raw_parts(descs, 256) };
            let hex: Vec<String> = bytes.chunks(8).map(|w| w.iter().rev().map(|b| format!("{b:02x}")).collect()).collect();
            tracing::info!(count, "structure builder: a batched build's first 256 bytes, as 64-bit words: {}", hex.join(" "));
        }
        // Each item: the build description (48 bytes) and the Xbox's 32.
        for i in 0..count as usize {
            // SAFETY: the title's array of `count` items of 80 bytes.
            let d: BuildDesc = unsafe { *(descs.add(i * ITEM) as *const BuildDesc) };
            if d.inputs.kind == 1 {
                c.bottoms.insert(d.dest);
            } else {
                note_top(c, &d);
            }
        }
    });
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void, *mut c_void, u32, *const u8) = unsafe { std::mem::transmute(original(2)) };
    if console_builds() {
        f(this, list, count, descs);
    }
    if victory_gpu::native_rt::on() && !descs.is_null() {
        // SAFETY: the title's array of `count` items of 80 bytes.
        let builds = (0..count as usize).filter_map(|i| native_build(unsafe { &*(descs.add(i * ITEM) as *const BuildDesc) })).collect();
        victory_gpu::native_rt::builds(list.cast_const().cast(), builds);
    }
}

extern "C" fn copy(this: *mut c_void, list: *mut c_void, dst: u64, src: u64, mode: u32) {
    with(|c| {
        c.copies += 1;
        c.copy_modes[(mode as usize).min(3)] += 1;
    });
    victory_gpu::native_rt::copied(dst, src);
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void, *mut c_void, u64, u64, u32) = unsafe { std::mem::transmute(original(3)) };
    if console_builds() {
        f(this, list, dst, src, mode)
    }
}

extern "C" fn prebuild(this: *mut c_void, inputs: *const Inputs, stream: *const c_void, out: *mut Prebuild) {
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void, *const Inputs, *const c_void, *mut Prebuild) = unsafe { std::mem::transmute(original(4)) };
    f(this, inputs, stream, out);
    if inputs.is_null() {
        return;
    }
    with(|c| {
        // SAFETY: the title's description and its answer, just given.
        unsafe {
            let inputs = *inputs;
            note_inputs(c, &inputs);
            if !out.is_null() {
                c.result_bytes[(inputs.kind as usize).min(1)] += (*out).result;
            }
        }
    });
}

extern "C" fn rehydrate_batched(this: *mut c_void, list: *mut c_void, count: u32, descs: *const BuildDesc, sizes: *const u64) -> i32 {
    with(|c| {
        c.rehydrate_calls += 1;
        c.rehydrate_items += u64::from(count);
        for i in 0..count as usize {
            // SAFETY: the title's array of `count` build descriptions.
            let d = unsafe { *descs.add(i) };
            if d.inputs.kind == 1 {
                c.bottoms.insert(d.dest);
            }
        }
    });
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void, *mut c_void, u32, *const BuildDesc, *const u64) -> i32 = unsafe { std::mem::transmute(original(5)) };
    let done = if console_builds() { f(this, list, count, descs, sizes) } else { 0 };
    if victory_gpu::native_rt::on() && !descs.is_null() {
        // SAFETY: the title's array of `count` build descriptions.
        let builds = (0..count as usize).filter_map(|i| native_build(unsafe { &*descs.add(i) })).collect();
        victory_gpu::native_rt::builds(list.cast_const().cast(), builds);
    }
    done
}

extern "C" fn morton64(this: *mut c_void, on: bool) {
    // (told when it changes: the title sets it before every build)
    static LAST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(2);
    if LAST.swap(u8::from(on), std::sync::atomic::Ordering::Relaxed) != u8::from(on) {
        tracing::info!(on, "structure builder: 64-bit Morton codes (VICTORY_BVH_CENSUS)");
    }
    // SAFETY: as above.
    let f: extern "C" fn(*mut c_void, bool) = unsafe { std::mem::transmute(original(6)) };
    f(this, on)
}
