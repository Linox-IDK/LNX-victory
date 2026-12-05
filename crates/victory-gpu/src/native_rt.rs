//! Native ray-tracing structures (local, `VICTORY_BVH_NATIVE=1`; phase 1 of
//! a native builder, off by default).
//!
//! The title builds its structures with the console's builder
//! (`XboxBvhBuilder.dll`): 35 translated stages that write AMD's node format
//! into title memory, which the title's ray-walking shaders read. Here the
//! same builds are recorded again as DirectX ray tracing builds, at the same
//! place of the title's list, into buffers of ours: the card's own builder,
//! from the same vertices and indices (the host copies of the title's
//! buffers, brought up to date as a draw's are). The title's structures are
//! still made as before and are what its shaders read; these are made beside
//! them, to show that every build can be done natively and what it costs,
//! before shaders are given them (phase 2).
//!
//! - A bottom-level build: its geometries' vertex, index and transform
//!   addresses through their host copies ([`crate::shadow::find`]), built
//!   into a structure of ours kept for the title's address.
//! - A copy (the title compacts its structures): the destination names the
//!   source's structure.
//! - A top-level build: its instances (`D3D12_RAYTRACING_INSTANCE_DESC`, as
//!   the title wrote them before the call) with each bottom structure's title
//!   address replaced by ours; instances naming one we have not built are
//!   left out (counted).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use crate::host::HostList;
use crate::object::Object;

/// Whether native builds are made (`VICTORY_BVH_NATIVE=1`).
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_NATIVE").is_some_and(|v| v == "1"))
}

/// A triangle geometry of a bottom-level build, as the title described it
/// (`D3D12_RAYTRACING_GEOMETRY_DESC`), with title addresses.
#[derive(Clone, Copy, Debug)]
pub struct Geometry {
    pub kind: u32,
    pub flags: u32,
    pub transform: u64,
    pub index_format: u32,
    pub vertex_format: u32,
    pub index_count: u32,
    pub vertex_count: u32,
    pub index_buffer: u64,
    pub vertex_start: u64,
    pub vertex_stride: u64,
}

/// One build the title asked for.
pub enum Build {
    Bottom { dest: u64, flags: u32, geometries: Vec<Geometry> },
    /// `instances`: 64 bytes each.
    /// `source`: the title's address of the instances.
    Top { dest: u64, flags: u32, instances: Vec<u8>, source: u64 },
}

/// A structure of ours.
struct Native {
    buffer: ID3D12Resource,
    size: u64,
    gpu: u64,
    /// Its place in a pool chunk ([`Pool`]), if it has one.
    slot: Option<Slot>,
}

/// A place in a chunk of the structures' pool: chunk, offset, size class.
#[derive(Clone, Copy)]
struct Slot {
    chunk: usize,
    offset: u64,
    class: u32,
}

/// The bytes of a chunk of the structures' pool.
const CHUNK: u64 = 256 << 20;
/// The smallest place in a chunk (a class is a power of two from here).
const LEAST: u64 = 64 << 10;

/// Structures' memory in big buffers, so that a new structure (some 200 a
/// second while the world streams in) is no buffer of its own to make: places
/// by power-of-two size class, given back a few frames after their structure
/// moved (what is in flight may still read the old one).
#[derive(Default)]
struct Pool {
    chunks: Vec<(ID3D12Resource, u64)>,
    /// The first byte no place of the last chunk has yet.
    end: u64,
    free: Vec<Vec<(usize, u64)>>,
    /// Places given back, free from this frame on.
    later: Vec<(u64, Slot)>,
}

impl Pool {
    fn class(size: u64) -> u32 {
        size.max(LEAST).next_power_of_two().trailing_zeros() - LEAST.trailing_zeros()
    }

    /// A place of at least `size` bytes: its buffer, GPU address and slot. None past a chunk's
    /// size (such a structure has a buffer of its own).
    fn take(&mut self, device: &ID3D12Device, size: u64) -> Option<(ID3D12Resource, u64, Slot)> {
        let frame = crate::frame::current();
        let (free, later) = (&mut self.free, &mut self.later);
        later.retain(|&(at, slot)| {
            if at > frame {
                return true;
            }
            let class = slot.class as usize;
            if free.len() <= class {
                free.resize_with(class + 1, Vec::new);
            }
            free[class].push((slot.chunk, slot.offset));
            false
        });
        let class = Self::class(size);
        let bytes = LEAST << class;
        if bytes > CHUNK {
            return None;
        }
        let (chunk, offset) = match self.free.get_mut(class as usize).and_then(Vec::pop) {
            Some(place) => place,
            None => {
                if self.chunks.is_empty() || self.end + bytes > CHUNK {
                    let made = buffer(device, CHUNK, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
                    // SAFETY: a live buffer.
                    let gpu = unsafe { made.GetGPUVirtualAddress() };
                    self.chunks.push((made, gpu));
                    self.end = 0;
                }
                let place = (self.chunks.len() - 1, self.end);
                self.end += bytes;
                place
            }
        };
        let (buffer, gpu) = &self.chunks[chunk];
        Some((buffer.clone(), gpu + offset, Slot { chunk, offset, class }))
    }

    /// `slot` is free again once the frames in flight are done with it.
    fn give_back(&mut self, slot: Slot) {
        self.later.push((crate::frame::current() + 4, slot));
    }
}

#[derive(Default)]
struct State {
    /// By the title's address of the structure.
    structures: HashMap<u64, Native>,
    /// A compacted copy's title address: its source's.
    aliases: HashMap<u64, u64>,
    scratch: Option<(ID3D12Resource, u64, u64)>,
    /// Bytes of the scratch the builds since the last barrier use (each its
    /// own, so that they run side by side), and the structures they build.
    scratch_used: u64,
    batch: HashSet<u64>,
    pool: Pool,
    /// Top-level structures shaders can find (phase 2.2): at most
    /// `NATIVE_SCENES`, in the lookup table's order.
    scenes: Vec<Scene>,
    /// Bumped when `scenes` changes: view heaps are written again.
    scene_version: u64,
    /// The next scene a new one takes the place of, when all are in use.
    next_scene: usize,
    /// The lookup table: an upload buffer, mapped.
    table: Option<(ID3D12Resource, usize)>,
    /// Per host view heap (by address): its block of slots (the table, then
    /// the scenes) and the scene version written there.
    heaps: HashMap<usize, (u32, u64)>,
    /// The native traces' counters (`victory_shader::emit::Shader::native_count`):
    /// the card's buffer, and the one each top-level build copies them to
    /// for us to read (mapped).
    counters: Option<(ID3D12Resource, ID3D12Resource, usize)>,
    /// Every title address a top-level structure was built at, and how many
    /// times a listed scene gave its place to another.
    titles: HashSet<u64>,
    replaced: u64,
    /// The geometry pool (upload memory, mapped; see [`geometry_words`]),
    /// the dwords used (from 1: 0 names none), and per bottom structure (by
    /// the title's address) its entry and words.
    geometry_pool: Option<(ID3D12Resource, usize)>,
    pool_used: u32,
    geometry: HashMap<u64, (u32, Vec<u32>)>,
    /// The instance tables' ring (upload memory, mapped), the one written
    /// last, and whether a scene's instances changed since.
    tables: Option<(ID3D12Resource, usize)>,
    table_now: u32,
    tables_stale: bool,
    /// Local diagnostics ([`sample_vertices`]).
    readback: Option<Readback>,
}

/// What the host copies hold of new bottom builds' vertices, copied in
/// their lists beside the builds and read here once the card has run them
/// (`VICTORY_RT_GEOMETRY_CHECK=1`).
struct Readback {
    buffer: ID3D12Resource,
    data: usize,
    used: u64,
    seen: HashSet<u64>,
    samples: Vec<Sample>,
    /// Vertices sampled, by largest extent: < 10, < 100, < 1000, < 10000,
    /// more; with a value not finite.
    buckets: [u64; 6],
    told: u32,
}

struct Sample {
    /// The instances as the CPU read them at the build call, for a sample
    /// of a top level's (else empty: a sample of vertices).
    cpu: Vec<u8>,
    dest: u64,
    format: u32,
    stride: u64,
    vertices: u64,
    at: u64,
    when: std::time::Instant,
}

const READBACK_BYTES: u64 = 64 << 20;
const SAMPLE_BYTES: u64 = 256 << 10;

/// The geometry pool's bytes (`victory_shader::emit::Shader::native_geometry`):
/// append-only, so that what a dispatch in flight reads stays.
const POOL_BYTES: u64 = 64 << 20;

/// The instance tables' ring: `NATIVE_TABLES` of `NATIVE_TABLE_BYTES`.
const TABLES_BYTES: u64 = victory_shader::emit::NATIVE_TABLES as u64 * victory_shader::emit::NATIVE_TABLE_BYTES as u64;

// SAFETY: D3D12 resources are free-threaded; the map is behind the mutex.
unsafe impl Send for State {}

/// A top-level structure of ours that shaders can find by the title's
/// address (phase 2.2).
struct Scene {
    title: u64,
    gpu: u64,
    buffer: ID3D12Resource,
    /// Per instance, its bottom structure's geometry pool entry (0: none).
    instances: Vec<u32>,
}

/// The lookup table's bytes: the count, then per scene its title range in
/// 256-byte units (low dword, high byte, low dword, high byte), from byte 16
/// (`victory_shader::emit::Shader::native_scene`).
const TABLE_BYTES: u64 = 16 + 16 * victory_shader::emit::NATIVE_SCENES as u64;

/// The bytes past a title structure's address that count as its own
/// (`VICTORY_NATIVE_SCENE_WINDOW`, 4096): the console's descriptor may name
/// the structure past its start.
fn scene_window() -> u64 {
    static BYTES: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_NATIVE_SCENE_WINDOW").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(4096)
    })
}

/// The top-level structure of ours for the title's `title` is one shaders can
/// find: listed (or its entry brought up to date), and the table written.
fn note_scene(state: &mut State, device: &ID3D12Device, title: u64) {
    state.titles.insert(title);
    let Some(native) = state.structures.get(&title) else { return };
    let (gpu, buffer) = (native.gpu, native.buffer.clone());
    if state.scenes.iter().any(|s| s.title == title && s.gpu == gpu) {
        return;
    }
    let most = victory_shader::emit::NATIVE_SCENES as usize;
    let scene = Scene { title, gpu, buffer, instances: Vec::new() };
    if let Some(at) = state.scenes.iter().position(|s| s.title == title) {
        state.scenes[at] = scene;
    } else if state.scenes.len() < most {
        state.scenes.push(scene);
    } else {
        let at = state.next_scene % most;
        state.next_scene += 1;
        state.scenes[at] = scene;
        state.replaced += 1;
    }
    state.scene_version += 1;
    if state.table.is_none() {
        state.table = table(device);
    }
    let Some((_, data)) = &state.table else { return };
    let mut words = vec![0u32; (TABLE_BYTES / 4) as usize];
    words[0] = state.scenes.len() as u32;
    for (i, s) in state.scenes.iter().enumerate() {
        let (start, end) = (s.title >> 8, (s.title + scene_window()).div_ceil(256));
        words[4 + 4 * i..8 + 4 * i].copy_from_slice(&[start as u32, (start >> 32) as u32 & 0xFF, end as u32, (end >> 32) as u32 & 0xFF]);
    }
    // SAFETY: the mapped table holds TABLE_BYTES.
    // shortcut: written in place; a shader reading it this moment may see
    // half of it (a scene changes when its structure outgrows its buffer).
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), *data as *mut u32, words.len()) };
}

/// The lookup table's buffer, in upload memory, mapped: its address.
fn table(device: &ID3D12Device) -> Option<(ID3D12Resource, usize)> {
    upload(device, TABLE_BYTES, "native ray-tracing scenes' lookup table")
}

/// A buffer in upload memory of `bytes`, zeroed and mapped: its address.
fn upload(device: &ID3D12Device, bytes: u64, what: &'static str) -> Option<(ID3D12Resource, usize)> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_UPLOAD, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes.next_multiple_of(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation and mapping of an upload buffer.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_GENERIC_READ, None, &mut made).ok()?;
        let made = made?;
        let mut data = std::ptr::null_mut();
        made.Map(0, None, Some(&mut data)).ok()?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
        crate::host::name(&made, || what.into());
        Some((made, data as usize))
    }
}

/// For a shader that finds native scenes (`USER_NATIVE_SCENES`): the slot of
/// `heap` where their lookup table is, the scenes in the slots after it,
/// written again if the scenes changed since. None without native builds or
/// slots.
fn heap_base(heap: &crate::descriptor::host::HostHeap) -> Option<u32> {
    if !on() {
        return None;
    }
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(State::default);
    let key = std::ptr::from_ref(heap) as usize;
    let (base, written) = match state.heaps.get(&key) {
        Some(&run) => run,
        // Held for the heap's life, as the memory copies' slots are: the
        // table, the scenes, the counters, the geometry pool, the instance
        // tables.
        None => match heap.dynamic(4 + victory_shader::emit::NATIVE_SCENES) {
            Some(base) => (base, u64::MAX),
            None => {
                ASKED[2].fetch_add(1, Relaxed);
                return None;
            }
        },
    };
    if written != state.scene_version {
        let device = crate::host::host()?.device.clone();
        if state.table.is_none() {
            state.table = table(&device);
        }
        if state.counters.is_none() {
            state.counters = counters(&device);
        }
        let (table, _) = state.table.as_ref()?;
        heap.raw_srv_at(base, table, TABLE_BYTES);
        if let Some((counters, _, _)) = &state.counters {
            heap.raw_uav_at(base + 1 + victory_shader::emit::NATIVE_SCENES, counters, 0, 256);
        }
        if state.geometry_pool.is_none() {
            state.geometry_pool = upload(&device, POOL_BYTES, "native ray-tracing geometry pool");
            state.pool_used = 1;
        }
        if state.tables.is_none() {
            state.tables = upload(&device, TABLES_BYTES, "native ray-tracing instance tables");
        }
        if let Some((pool, _)) = &state.geometry_pool {
            heap.raw_srv_at(base + 2 + victory_shader::emit::NATIVE_SCENES, pool, POOL_BYTES);
        }
        if let Some((tables, _)) = &state.tables {
            heap.raw_srv_at(base + 3 + victory_shader::emit::NATIVE_SCENES, tables, TABLES_BYTES);
        }
        for i in 0..victory_shader::emit::NATIVE_SCENES {
            match state.scenes.get(i as usize) {
                Some(s) => heap.scene_at(base + 1 + i, Some(&s.buffer), s.gpu),
                None => heap.scene_at(base + 1 + i, None, 0),
            }
        }
        state.heaps.insert(key, (base, state.scene_version));
    }
    if state.tables_stale {
        write_tables(state);
    }
    // (the instance table this dispatch reads: bits 24-27; the switches of
    // the reflections' vertex answers: bits 28, 29)
    Some(base | state.table_now << 24 | answer_switches() << 28)
}

/// `VICTORY_RT_NATIVE_SWAP=1` (bit 0: the triangle's vertices in the other
/// order) and `VICTORY_RT_NATIVE_W2O=1` (bit 1: the instance's rows as
/// world-to-object) for the reflections' answers, in the scenes word.
fn answer_switches() -> u32 {
    static S: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *S.get_or_init(|| {
        let on = |n: &str| std::env::var_os(n).is_some_and(|v| v == "1");
        u32::from(on("VICTORY_RT_NATIVE_SWAP")) | u32::from(on("VICTORY_RT_NATIVE_W2O")) << 1
    })
}

/// A bottom structure's geometries as the shaders read them from the pool:
/// the count, then per geometry its index buffer, vertices (title
/// addresses, low and high dword), stride, index format | vertex format <<
/// 16, transform (title address; 0 for none).
fn geometry_words(geometries: &[Geometry]) -> Vec<u32> {
    let mut w = vec![geometries.len() as u32];
    for g in geometries {
        let ib = if g.index_count > 0 { g.index_buffer } else { 0 };
        w.extend_from_slice(&[
            ib as u32,
            (ib >> 32) as u32,
            g.vertex_start as u32,
            (g.vertex_start >> 32) as u32,
            g.vertex_stride as u32,
            g.index_format & 0xFFFF | g.vertex_format << 16,
            g.transform as u32,
            (g.transform >> 32) as u32,
        ]);
    }
    w
}

/// The bottom structure the title built at `dest` has these geometries:
/// in the pool (again only if they changed; a full pool takes no more).
fn note_geometry(state: &mut State, device: &ID3D12Device5, dest: u64, geometries: &[Geometry]) {
    let words = geometry_words(geometries);
    if state.geometry.get(&dest).is_some_and(|(_, w)| *w == words) {
        return;
    }
    if state.geometry_pool.is_none()
        && let Ok(plain) = device.cast::<ID3D12Device>()
    {
        state.geometry_pool = upload(&plain, POOL_BYTES, "native ray-tracing geometry pool");
        state.pool_used = 1;
    }
    let Some((_, data)) = &state.geometry_pool else { return };
    let at = state.pool_used;
    if u64::from(at) * 4 + words.len() as u64 * 4 > POOL_BYTES {
        POOL_FULL.fetch_add(1, Relaxed);
        return;
    }
    // SAFETY: inside the mapped pool (checked above); dwords no dispatch reads yet.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), (*data as *mut u32).add(at as usize), words.len()) };
    state.pool_used += words.len() as u32;
    state.geometry.insert(dest, (at, words));
}

/// Geometry ranges past the end of their host copy ([`host_address`]).
static SHORT: AtomicU64 = AtomicU64::new(0);

/// `VICTORY_BVH_NATIVE_SHORT_OUT=1`: a bottom structure with a range past
/// the end of its host copy is left out (else it is built, reading past it).
fn short_out() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_BVH_NATIVE_SHORT_OUT").is_some_and(|v| v == "1"))
}

/// Bottom structures left out of the full geometry pool.
static POOL_FULL: AtomicU64 = AtomicU64::new(0);

/// With `VICTORY_RT_GEOMETRY_CHECK=1`, the first time the title builds at
/// `dest`: up to [`SAMPLE_BYTES`] of each geometry's vertices as its host
/// copy holds them, copied in `list` (where the build reads them) into the
/// readback buffer, for [`read_samples`].
fn sample_vertices(state: &mut State, device: &ID3D12Device5, list: &ID3D12GraphicsCommandList4, dest: u64, geometries: &[Geometry]) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_RT_GEOMETRY_CHECK").is_some_and(|v| v == "1")) {
        return;
    }
    make_readback(state, device);
    let Some(rb) = state.readback.as_mut() else { return };
    if !rb.seen.insert(dest) {
        return;
    }
    for g in geometries {
        let size = bytes_of(g.vertex_format);
        if g.vertex_stride < size || g.vertex_count == 0 {
            continue;
        }
        let Some(shadow) = crate::shadow::find(g.vertex_start, 1) else { continue };
        let whole = u64::from(g.vertex_count - 1) * g.vertex_stride + size;
        let len = whole.min(SAMPLE_BYTES).min(shadow.left(g.vertex_start));
        let vertices = if len < size { 0 } else { (len - size) / g.vertex_stride + 1 };
        if vertices == 0 || rb.used + len > READBACK_BYTES {
            continue;
        }
        // SAFETY: both buffers live; the ranges inside them.
        unsafe { list.CopyBufferRegion(&rb.buffer, rb.used, &shadow.buffer, shadow.offset(g.vertex_start), len) };
        rb.samples.push(Sample { cpu: Vec::new(), dest, format: g.vertex_format, stride: g.vertex_stride, vertices, at: rb.used, when: std::time::Instant::now() });
        rb.used = (rb.used + len).next_multiple_of(16);
    }
}

/// An IEEE half float's value.
fn half_to_f32(h: u16) -> f32 {
    let (sign, exp, frac) = ((h >> 15) as u32, ((h >> 10) & 0x1f) as u32, (h & 0x3ff) as u32);
    let bits = match (exp, frac) {
        (0, 0) => sign << 31,
        (0, f) => {
            // (subnormal)
            let v = f as f32 / 1024.0 * 2f32.powi(-14);
            return if sign == 1 { -v } else { v };
        }
        (31, 0) => sign << 31 | 0x7f80_0000,
        (31, f) => sign << 31 | 0x7f80_0000 | f << 13,
        (e, f) => sign << 31 | (e + 112) << 23 | f << 13,
    };
    f32::from_bits(bits)
}

/// The readback buffer of the checks, made once.
fn make_readback(state: &mut State, device: &ID3D12Device5) {
    if state.readback.is_none() {
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: READBACK_BYTES,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut made: Option<ID3D12Resource> = None;
        // SAFETY: plain creation and mapping of a readback buffer.
        let ok = unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut made) }.is_ok();
        let Some(buffer) = made.filter(|_| ok) else { return };
        let mut data = std::ptr::null_mut();
        // SAFETY: a readback buffer, mapped for the run.
        if unsafe { buffer.Map(0, None, Some(&mut data)) }.is_err() {
            return;
        }
        state.readback = Some(Readback { buffer, data: data as usize, used: 0, seen: HashSet::new(), samples: Vec::new(), buckets: [0; 6], told: 0 });
    }
}

/// With `VICTORY_RT_INSTANCE_CHECK=1`, for a top level of at most four
/// instances (a few times per title address): its instances as the host copy
/// holds them where the build reads them, beside those the CPU read at the
/// call ([`read_samples`] compares the two).
fn sample_instances(state: &mut State, device: &ID3D12Device5, list: &ID3D12GraphicsCommandList4, dest: u64, source: u64, cpu: &[u8]) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_RT_INSTANCE_CHECK").is_some_and(|v| v == "1")) {
        return;
    }
    static TIMES: Mutex<Option<HashMap<u64, u32>>> = Mutex::new(None);
    if cpu.is_empty() || cpu.len() > 4 * 64 || source == 0 {
        return;
    }
    {
        let mut t = TIMES.lock().unwrap_or_else(|e| e.into_inner());
        let n = t.get_or_insert_with(HashMap::new).entry(dest).or_default();
        *n += 1;
        // (the first few, then every 300th)
        if *n > 3 && !(*n).is_multiple_of(300) {
            return;
        }
    }
    make_readback(state, device);
    let Some(rb) = state.readback.as_mut() else { return };
    let len = cpu.len() as u64;
    let Some(shadow) = crate::shadow::find(source, len) else { return };
    if shadow.left(source) < len || rb.used + len > READBACK_BYTES {
        return;
    }
    // SAFETY: both buffers live; the ranges inside them.
    unsafe { list.CopyBufferRegion(&rb.buffer, rb.used, &shadow.buffer, shadow.offset(source), len) };
    rb.samples.push(Sample { cpu: cpu.to_vec(), dest, format: 0, stride: 64, vertices: len / 64, at: rb.used, when: std::time::Instant::now() });
    rb.used = (rb.used + len).next_multiple_of(16);
}

/// The samples of [`sample_vertices`] old enough that the card has run
/// their lists: their vertices' bounds, counted and the odd ones told.
fn read_samples(state: &mut State) {
    let Some(rb) = state.readback.as_mut() else { return };
    let ready: Vec<Sample> = {
        let (old, young): (Vec<Sample>, Vec<Sample>) = std::mem::take(&mut rb.samples).into_iter().partition(|s| s.when.elapsed().as_secs() >= 20);
        rb.samples = young;
        old
    };
    for s in &ready {
        if !s.cpu.is_empty() {
            // SAFETY: inside the mapped readback buffer (the sample's bytes).
            let gpu = unsafe { std::slice::from_raw_parts((rb.data + s.at as usize) as *const u8, s.cpu.len()) };
            let floats = |b: &[u8]| -> Vec<f32> { (0..12).map(|k| f32::from_le_bytes(b[4 * k..4 * k + 4].try_into().unwrap_or_default())).collect() };
            let words = |b: &[u8]| -> String { b[48..64].chunks(4).map(|c| format!("{:08x}", u32::from_le_bytes(c.try_into().unwrap_or_default()))).collect::<Vec<_>>().join(" ") };
            tracing::info!(
                "instances check: top level {:#x}, {} instance(s), the first: {}; as the CPU read it: {:?} {}; as the card has it: {:?} {}",
                s.dest,
                s.vertices,
                if gpu == &s.cpu[..] { "the same" } else { "DIFFERENT" },
                floats(&s.cpu),
                words(&s.cpu),
                floats(gpu),
                words(gpu)
            );
            continue;
        }
        let three = s.format == DXGI_FORMAT_R32G32B32_FLOAT.0 as u32;
        let (mut lo, mut hi, mut finite) = ([f32::MAX; 3], [f32::MIN; 3], true);
        for v in 0..s.vertices {
            let o = (s.at + v * s.stride) as usize;
            // SAFETY: inside the mapped readback buffer (the sample's bytes).
            let f = |k: usize| unsafe { std::ptr::read_unaligned((rb.data + o + 4 * k) as *const f32) };
            // SAFETY: as above.
            let h = |k: usize| unsafe { std::ptr::read_unaligned((rb.data + o + 2 * k) as *const u16) };
            let p = match DXGI_FORMAT(s.format as i32) {
                DXGI_FORMAT_R16G16B16A16_SNORM => [0, 1, 2].map(|k| (f32::from(h(k) as i16) / 32767.0).max(-1.0)),
                DXGI_FORMAT_R16G16B16A16_UNORM => [0, 1, 2].map(|k| f32::from(h(k)) / 65535.0),
                DXGI_FORMAT_R16G16B16A16_FLOAT => [0, 1, 2].map(|k| half_to_f32(h(k))),
                _ => [f(0), f(1), if three { f(2) } else { 0.0 }],
            };
            for k in 0..3 {
                if !p[k].is_finite() {
                    finite = false;
                    continue;
                }
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        // (format 16 at stride 8: its bytes as four 16-bit values, half
        // floats or normalized, and raw)
        if s.format == DXGI_FORMAT_R32G32_FLOAT.0 as u32 && rb.told < 60 {
            // SAFETY: inside the mapped readback buffer (the sample's bytes).
            let h = |v: u64, k: u64| unsafe { std::ptr::read_unaligned((rb.data + (s.at + v * s.stride + 2 * k) as usize) as *const u16) };
            let n = s.vertices.min(4096);
            let (mut hl, mut hh, mut nl, mut nh) = ([f32::MAX; 4], [f32::MIN; 4], [f32::MAX; 4], [f32::MIN; 4]);
            for v in 0..n {
                for k in 0..4u64 {
                    let x = h(v, k);
                    let half = half_to_f32(x);
                    let norm = (f32::from(x as i16) / 32767.0).max(-1.0);
                    let k = k as usize;
                    if half.is_finite() {
                        hl[k] = hl[k].min(half);
                        hh[k] = hh[k].max(half);
                    }
                    nl[k] = nl[k].min(norm);
                    nh[k] = nh[k].max(norm);
                }
            }
            let raw: Vec<String> = (0..s.vertices.min(4)).map(|v| format!("{:04x} {:04x} {:04x} {:04x}", h(v, 0), h(v, 1), h(v, 2), h(v, 3))).collect();
            rb.told += 1;
            tracing::info!(
                "geometry check, format 16 at stride {} as 16-bit values: {:#x} ({} vertices): as half floats {hl:?}..{hh:?}; as snorm {nl:?}..{nh:?}; first vertices {}",
                s.stride,
                s.dest,
                s.vertices,
                raw.join(" | ")
            );
        }
        let extent = (0..3).map(|k| hi[k] - lo[k]).fold(0.0f32, f32::max);
        let bucket = match extent {
            e if e < 10.0 => 0,
            e if e < 100.0 => 1,
            e if e < 1000.0 => 2,
            e if e < 10000.0 => 3,
            _ => 4,
        };
        rb.buckets[bucket] += 1;
        if !finite {
            rb.buckets[5] += 1;
        }
        if (bucket >= 3 || !finite) && rb.told < 30 && s.format != DXGI_FORMAT_R32G32_FLOAT.0 as u32 {
            rb.told += 1;
            tracing::info!(
                "geometry check, as the card has it: bottom structure {:#x}: format {} stride {} ({} vertices sampled), bounds {lo:?}..{hi:?}{}",
                s.dest,
                s.format,
                s.stride,
                s.vertices,
                if finite { "" } else { ", values not finite" }
            );
        }
    }
    if !ready.is_empty() {
        let b = rb.buckets;
        tracing::info!(
            "geometry check, as the card has it (VICTORY_RT_GEOMETRY_CHECK): geometries sampled by extent <10 {}, <100 {}, <1000 {}, <10000 {}, more {}; {} with values not finite; {} waiting, {} MB of the readback used",
            b[0], b[1], b[2], b[3], b[4], b[5], rb.samples.len(), rb.used >> 20
        );
    }
}

/// The pool entry of the bottom structure the title's `at` names (0: none).
fn geometry_of(state: &State, mut at: u64) -> u32 {
    for _ in 0..4 {
        if let Some((entry, _)) = state.geometry.get(&at) {
            return *entry;
        }
        match state.aliases.get(&at) {
            Some(&a) => at = a,
            None => return 0,
        }
    }
    0
}

/// The scenes' instances into the next instance table of the ring: per
/// scene (in the lookup table's order) its instances' start and count, then
/// the instances' pool entries.
fn write_tables(state: &mut State) {
    state.tables_stale = false;
    let Some((_, data)) = &state.tables else { return };
    let most = (victory_shader::emit::NATIVE_TABLE_BYTES / 4) as usize;
    let head = 2 * victory_shader::emit::NATIVE_SCENES as usize;
    let mut words = vec![0u32; head];
    for (i, s) in state.scenes.iter().enumerate() {
        let n = s.instances.len().min(most - words.len());
        words[2 * i] = words.len() as u32;
        words[2 * i + 1] = n as u32;
        words.extend_from_slice(&s.instances[..n]);
    }
    let next = (state.table_now + 1) % victory_shader::emit::NATIVE_TABLES;
    let at = next as usize * most;
    // SAFETY: inside the mapped ring; the table the dispatches recorded since
    // the last `NATIVE_TABLES - 1` writes read is another.
    unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), (*data as *mut u32).add(at), words.len()) };
    state.table_now = next;
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

/// The user-data word of a program that finds native scenes
/// (`USER_NATIVE_SCENES`) for a dispatch with view heap `heap`: see
/// [`heap_base`]; u32::MAX for none.
pub(crate) fn scenes_word(heap: Option<&crate::descriptor::host::HostHeap>) -> u32 {
    ASKED[0].fetch_add(1, Relaxed);
    let Some(heap) = heap else {
        ASKED[1].fetch_add(1, Relaxed);
        return u32::MAX;
    };
    match heap_base(heap) {
        Some(base) => {
            ASKED[3].fetch_add(1, Relaxed);
            base
        }
        None => u32::MAX,
    }
}

/// Since the start: the native scenes' word asked for, of that without a
/// view heap of ours, without free slots in it, given.
static ASKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// The counters' buffer of the card's (unordered access) and the one they
/// are copied to, mapped.
fn counters(device: &ID3D12Device) -> Option<(ID3D12Resource, ID3D12Resource, usize)> {
    let gpu = buffer(device, 256, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 256,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut back: Option<ID3D12Resource> = None;
    // SAFETY: plain creation and mapping of a readback buffer.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).ok()?;
        let back = back?;
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data)).ok()?;
        crate::host::name(&gpu, || "native ray-tracing counters".into());
        Some((gpu, back, data as usize))
    }
}

/// The counters copied to where we read them, in `list` (at a top-level
/// build: every frame).
fn copy_counters(state: &State, list: &ID3D12GraphicsCommandList4) {
    let Some((gpu, back, _)) = &state.counters else { return };
    let transition = |before, after| D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(gpu.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: before,
                StateAfter: after,
            }),
        },
    };
    // SAFETY: an open list; both buffers live in `state` for the process.
    let release = |b: D3D12_RESOURCE_BARRIER| {
        // SAFETY: a transition barrier made above, used and done with.
        let t = std::mem::ManuallyDrop::into_inner(unsafe { b.Anonymous.Transition });
        drop(std::mem::ManuallyDrop::into_inner(t.pResource));
    };
    let (to_copy, back_to_uav) = (
        transition(D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE),
        transition(D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_UNORDERED_ACCESS),
    );
    unsafe {
        list.ResourceBarrier(std::slice::from_ref(&to_copy));
        list.CopyBufferRegion(back, 0, gpu, 0, 28);
        list.ResourceBarrier(std::slice::from_ref(&back_to_uav));
    }
    release(to_copy);
    release(back_to_uav);
}

/// Since the start: bottom builds made, top builds made, bottom builds left
/// out (a geometry without a host copy), triangles, instances given,
/// instances left out (their bottom structure unknown), builds that failed,
/// bytes of structures held.
static STATS: [AtomicU64; 8] = [const { AtomicU64::new(0) }; 8];
static SAID: Mutex<Option<std::time::Instant>> = Mutex::new(None);

fn say() {
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.is_some_and(|t| t.elapsed() < std::time::Duration::from_secs(10)) {
        return;
    }
    *said = Some(std::time::Instant::now());
    if victory_shader::traversal::native_trace_mode() != 0 {
        let a = |i: usize| ASKED[i].load(Relaxed);
        let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(state) = guard.as_mut() {
            read_samples(state);
        }
        if let Some(state) = guard.as_ref() {
            let mut c = [0u32; 7];
            if let Some((_, _, data)) = &state.counters {
                // SAFETY: the mapped readback buffer holds 28 bytes of counters.
                unsafe { std::ptr::copy_nonoverlapping(*data as *const u32, c.as_mut_ptr(), 7) };
            }
            let listed: Vec<String> = state.scenes.iter().map(|s| format!("{:#x}", s.title)).collect();
            tracing::info!(
                "native traces (VICTORY_RT_NATIVE_TRACE): the scenes' word asked for {} times, given {}, {} without a view heap of ours, {} without free slots; shader waves with the table {}, that found a scene {}; lanes traced {}, hits {}; closest-hit walks {} rays, candidates looked at {}, committed {}; {} top-level structures seen at {} title addresses, {} listed (a place given up {} times): {}",
                a(0),
                a(3),
                a(1),
                a(2),
                c[0],
                c[1],
                c[2],
                c[3],
                c[6],
                c[4],
                c[5],
                STATS[1].load(Relaxed),
                state.titles.len(),
                state.scenes.len(),
                state.replaced,
                listed.join(" ")
            );
        }
    }
    let g = |i: usize| STATS[i].load(Relaxed);
    static LAST: Mutex<(u64, [u64; 5])> = Mutex::new((0, [0; 5]));
    {
        let frame = crate::frame::current();
        let now: [u64; 5] = std::array::from_fn(|i| CPU[i].load(Relaxed));
        let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
        let frames = frame.saturating_sub(last.0).max(1) as f64;
        let ms = |i: usize| (now[i] - last.1[i]) as f64 / 1e6 / frames;
        tracing::info!(
            "native builds on the CPU, per frame: {:.2} ms in the title's calls, {:.2} ms recording them ({:.2} finding host copies, {:.2} refreshing them, {:.2} prebuild sizes)",
            ms(0),
            ms(1),
            ms(2),
            ms(3),
            ms(4)
        );
        *last = (frame, now);
    }
    tracing::info!(
        "native ray-tracing builds (VICTORY_BVH_NATIVE): bottom {} built, {} left out (no host copy of a geometry); top {} built, {} instances given, {} inactive (unknown bottom structure); {} failed; {} triangles; {} MB of structures",
        g(0),
        g(2),
        g(1),
        g(4),
        g(5),
        g(6),
        g(3),
        g(7) >> 20
    );
}

/// Local diagnostics: the title structure that starts nearest at or below
/// `addr` (within 64 MiB): its address, `addr`'s offset in it, and whether it
/// is a top-level one.
pub(crate) fn near_structure(addr: u64) -> Option<(u64, u64, bool)> {
    let guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.as_ref()?;
    let dest = state.structures.keys().chain(state.aliases.keys()).copied().filter(|&d| d <= addr && addr - d < 64 << 20).max()?;
    Some((dest, addr - dest, state.titles.contains(&dest)))
}

/// The title's structure copy `dst` (compaction) is `src`'s.
pub fn copied(dst: u64, src: u64) {
    if !on() || dst == src {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    state.get_or_insert_with(State::default).aliases.insert(dst, src);
}

/// Records `builds` at this place of the title's list `list`. False if the
/// list records nowhere.
pub fn builds(list: *const Object, builds: Vec<Build>) -> bool {
    if !on() || builds.is_empty() {
        return false;
    }
    let began = std::time::Instant::now();
    let done = crate::list::external(list, Box::new(move |host| {
        let began = std::time::Instant::now();
        let r = record(host, &builds);
        CPU[1].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        r
    }));
    CPU[0].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    done
}

/// Since the start, nanoseconds of the CPU: in [`builds`] (the title's thread, recording
/// included where the list is recorded at once), in [`record`], and in it finding host
/// copies, refreshing them, asking for prebuild sizes.
static CPU: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A geometry as its vertices are read: the title's format 16
/// (R32G32_FLOAT) at a stride of 8 holds four 16-bit normalized values (its
/// bytes, read back from the card, are box-shaped as SNORM16 and noise as
/// floats), read as `VICTORY_BVH_NATIVE_FORMAT16` (a DXGI number; 13,
/// R16G16B16A16_SNORM, unless set); a stride's bit 15 is a flag of the
/// title's (such a geometry shares its sibling's vertices at its stride).
fn as_read(g: &Geometry) -> Geometry {
    static F16: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    let f16 = *F16.get_or_init(|| std::env::var("VICTORY_BVH_NATIVE_FORMAT16").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(13));
    static SEEN: Mutex<Option<HashMap<(u32, u64), u64>>> = Mutex::new(None);
    static TOLD: AtomicU64 = AtomicU64::new(0);
    {
        let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
        let seen = seen.get_or_insert_with(HashMap::new);
        *seen.entry((g.vertex_format, g.vertex_stride)).or_default() += 1;
        if TOLD.fetch_add(1, Relaxed).is_multiple_of(20000) {
            let mut all: Vec<_> = seen.iter().map(|(k, v)| (*k, *v)).collect();
            all.sort_by_key(|x| std::cmp::Reverse(x.1));
            tracing::info!("native builds: geometries by (vertex format, stride) as the title gives them: {all:?}");
        }
    }
    let mut g = *g;
    g.vertex_stride &= !0x8000;
    if g.vertex_format == DXGI_FORMAT_R32G32_FLOAT.0 as u32 && g.vertex_stride == 8 {
        g.vertex_format = f16;
    }
    g
}

/// `VICTORY_BVH_NATIVE_LEAVE_FORMAT`: bottom structures with a geometry of
/// this vertex format (DXGI number) are left out (local A/B tests).
fn leave_format() -> Option<u32> {
    static F: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *F.get_or_init(|| std::env::var("VICTORY_BVH_NATIVE_LEAVE_FORMAT").ok().and_then(|v| v.trim().parse().ok()))
}

/// Reads `len` bytes of the title's memory at `at` (as the CPU has it), if
/// they are there.
fn read_title(at: u64, len: usize) -> Option<Vec<u8>> {
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut out = vec![0u8; len];
    let mut got = 0usize;
    // SAFETY: a read of our own process into `out`, which holds `len` bytes.
    let ok = unsafe { ReadProcessMemory(GetCurrentProcess(), at as *const std::ffi::c_void, out.as_mut_ptr().cast(), len, &mut got) };
    (ok != 0 && got == len).then_some(out)
}

/// Local diagnostics (`VICTORY_RT_GEOMETRY_CHECK=1`), once per bottom
/// structure's title address: its geometries' vertex bounds as title memory
/// holds them for the CPU (geometries checked, unreadable, with a value not
/// finite, by largest extent: < 10, < 100, < 1000, < 10000, more; indices
/// past the vertex count; transforms not finite or past 1000 in scale).
fn check_geometry(dest: u64, geometries: &[Geometry]) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| std::env::var_os("VICTORY_RT_GEOMETRY_CHECK").is_some_and(|v| v == "1")) {
        return;
    }
    static SEEN: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
    static C: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];
    static TOLD: AtomicU64 = AtomicU64::new(0);
    if !SEEN.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(HashSet::new).insert(dest) {
        return;
    }
    let f = |b: &[u8], o: usize| f32::from_le_bytes(b[o..o + 4].try_into().unwrap_or_default());
    for g in geometries {
        C[0].fetch_add(1, Relaxed);
        let size = bytes_of(g.vertex_format) as usize;
        let (n, stride) = (g.vertex_count as usize, g.vertex_stride as usize);
        if n == 0 || n > 8_000_000 || stride < size.min(8) {
            continue;
        }
        let Some(b) = read_title(g.vertex_start, (n - 1) * stride + size) else {
            C[1].fetch_add(1, Relaxed);
            continue;
        };
        let three = g.vertex_format == DXGI_FORMAT_R32G32B32_FLOAT.0 as u32;
        let (mut lo, mut hi, mut finite) = ([f32::MAX; 3], [f32::MIN; 3], true);
        for v in 0..n {
            let o = v * stride;
            let p = [f(&b, o), f(&b, o + 4), if three { f(&b, o + 8) } else { 0.0 }];
            for k in 0..3 {
                if !p[k].is_finite() {
                    finite = false;
                    continue;
                }
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        if !finite {
            C[2].fetch_add(1, Relaxed);
        }
        let extent = (0..3).map(|k| hi[k] - lo[k]).fold(0.0f32, f32::max);
        let bucket = match extent {
            e if e < 10.0 => 3,
            e if e < 100.0 => 4,
            e if e < 1000.0 => 5,
            e if e < 10000.0 => 6,
            _ => 7,
        };
        C[bucket].fetch_add(1, Relaxed);
        let mut past = 0u32;
        if g.index_count > 0 && g.index_buffer != 0 && g.index_format == DXGI_FORMAT_R16_UINT.0 as u32 {
            if let Some(ib) = read_title(g.index_buffer, g.index_count as usize * 2) {
                past = ib.chunks_exact(2).map(|c| u32::from(u16::from_le_bytes([c[0], c[1]]))).filter(|&i| i >= g.vertex_count).count() as u32;
            }
            if past > 0 {
                C[8].fetch_add(1, Relaxed);
            }
        }
        let mut moved = String::new();
        if g.transform != 0
            && let Some(t) = read_title(g.transform, 48)
        {
            let m: Vec<f32> = (0..12).map(|k| f(&t, 4 * k)).collect();
            let scale = [0, 1, 2, 4, 5, 6, 8, 9, 10].iter().map(|&k| m[k].abs()).fold(0.0f32, f32::max);
            if m.iter().any(|x| !x.is_finite()) || scale > 1000.0 {
                C[9].fetch_add(1, Relaxed);
            }
            moved = format!(" transform {m:?}");
        }
        if (bucket >= 6 || !finite || past > 0) && TOLD.fetch_add(1, Relaxed) < 40 {
            tracing::info!(
                "geometry check: bottom structure {dest:#x}: format {} stride {stride} vertices {n} indices {} ({past} past the vertices), bounds {lo:?}..{hi:?}{}{moved}",
                g.vertex_format,
                g.index_count,
                if finite { "" } else { ", values not finite" }
            );
        }
    }
    if C[0].load(Relaxed) % 2000 < geometries.len() as u64 {
        let c: Vec<u64> = C.iter().map(|x| x.load(Relaxed)).collect();
        tracing::info!(
            "geometry check (VICTORY_RT_GEOMETRY_CHECK): {} geometries, {} unreadable, {} with values not finite; extents <10 {}, <100 {}, <1000 {}, <10000 {}, more {}; {} with indices past the vertices; {} transforms odd; {} ranges past their host copy's end (all builds); {} left out of the full pool",
            c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7], c[8], c[9], SHORT.load(Relaxed), POOL_FULL.load(Relaxed)
        );
    }
}

fn bytes_of(format: u32) -> u64 {
    match DXGI_FORMAT(format as i32) {
        DXGI_FORMAT_R32G32B32_FLOAT => 12,
        DXGI_FORMAT_R32G32_FLOAT => 8,
        DXGI_FORMAT_R16G16B16A16_FLOAT | DXGI_FORMAT_R16G16B16A16_SNORM | DXGI_FORMAT_R16G16B16A16_UNORM => 8,
        DXGI_FORMAT_R16G16_FLOAT | DXGI_FORMAT_R16G16_SNORM => 4,
        _ => 12,
    }
}

fn index_bytes(format: u32) -> u64 {
    match DXGI_FORMAT(format as i32) {
        DXGI_FORMAT_R16_UINT => 2,
        DXGI_FORMAT_R32_UINT => 4,
        _ => 0,
    }
}

/// The host address of `len` bytes of title memory at `at`, brought up to
/// date when `host` runs, as a draw's root view is (`draw.rs`).
fn host_address(host: &HostList, at: u64, len: u64) -> Option<u64> {
    let began = std::time::Instant::now();
    let shadow = crate::shadow::find(at, len.max(1));
    CPU[2].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    let shadow = shadow?;
    // (a range past the end of its host copy: the build would read past it)
    if shadow.left(at) < len {
        SHORT.fetch_add(1, Relaxed);
        if short_out() {
            return None;
        }
    }
    let len = len.min(shadow.left(at));
    let began = std::time::Instant::now();
    shadow.refresh(host, at, len);
    CPU[3].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    Some(shadow.gpu(at))
}

/// A buffer of the card's for structures (`state`) or scratch.
fn buffer(device: &ID3D12Device, size: u64, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: size.max(256),
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a buffer of the card's.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.ok()?;
    if let Some(b) = &made {
        crate::host::name(b, || "native ray-tracing structure".into());
    }
    made
}

/// The structure of ours for the title's `dest`, at least `size` bytes; one
/// it outgrew is kept by `host` and let go after the submissions in flight.
fn structure(state: &mut State, device: &ID3D12Device, host: &HostList, dest: u64, size: u64) -> Option<u64> {
    if let Some(n) = state.structures.get(&dest)
        && n.size >= size
    {
        return Some(n.gpu);
    }
    let native = match state.pool.take(device, size) {
        Some((buffer, gpu, slot)) => Native { buffer, size: LEAST << slot.class, gpu, slot: Some(slot) },
        None => {
            let size = size.next_multiple_of(64 << 10);
            let made = buffer(device, size, D3D12_RESOURCE_STATE_RAYTRACING_ACCELERATION_STRUCTURE)?;
            // SAFETY: a live buffer.
            let gpu = unsafe { made.GetGPUVirtualAddress() };
            Native { buffer: made, size, gpu, slot: None }
        }
    };
    let gpu = native.gpu;
    STATS[7].fetch_add(native.size, Relaxed);
    if let Some(old) = state.structures.insert(dest, native) {
        STATS[7].fetch_sub(old.size, Relaxed);
        match old.slot {
            Some(slot) => state.pool.give_back(slot),
            None => {
                host.keep(&old.buffer);
                crate::host::retire_resource(old.buffer);
            }
        }
    }
    Some(gpu)
}

/// Scratch memory of at least `size` bytes (one, behind a barrier per build).
fn scratch(
    state: &mut State,
    device: &ID3D12Device,
    host: &HostList,
    list: &ID3D12GraphicsCommandList4,
    size: u64,
) -> Option<(ID3D12Resource, u64)> {
    let size = size.max(1).next_multiple_of(256);
    let fits = |s: &State| s.scratch.as_ref().is_some_and(|(_, cap, _)| s.scratch_used + size <= *cap);
    if !fits(state) && state.scratch_used > 0 {
        // The builds before are done with the scratch they share out.
        uav_barrier(list);
        state.scratch_used = 0;
        state.batch.clear();
    }
    if !fits(state) {
        let cap = size.next_power_of_two().max(64 << 20);
        let made = buffer(device, cap, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)?;
        // SAFETY: a live buffer.
        let gpu = unsafe { made.GetGPUVirtualAddress() };
        if let Some((old, ..)) = state.scratch.replace((made, cap, gpu)) {
            host.keep(&old);
            crate::host::retire_resource(old);
        }
    }
    let (b, _, gpu) = state.scratch.as_ref()?;
    let at = *gpu + state.scratch_used;
    state.scratch_used += size;
    Some((b.clone(), at))
}

/// The address of the structure of ours the title's `at` names.
fn resolve(state: &State, mut at: u64) -> Option<u64> {
    for _ in 0..4 {
        if let Some(n) = state.structures.get(&at) {
            return Some(n.gpu);
        }
        at = *state.aliases.get(&at)?;
    }
    None
}

fn uav_barrier(list: &ID3D12GraphicsCommandList4) {
    let barrier = D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 { UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER { pResource: std::mem::ManuallyDrop::new(None) }) },
    };
    // SAFETY: an open list; a barrier on all unordered access.
    unsafe { list.ResourceBarrier(&[barrier]) };
}

fn record(host: &HostList, builds: &[Build]) -> bool {
    let Some(h) = crate::host::host() else { return false };
    let (Ok(device), Ok(list)) = (h.device.cast::<ID3D12Device5>(), host.list.cast::<ID3D12GraphicsCommandList4>()) else {
        return false;
    };
    const PERFORM_UPDATE: u32 = 0x20;
    let label = if builds.iter().any(|b| matches!(b, Build::Top { .. })) { "our native builds (with a top level)" } else { "our native builds (bottom only)" };
    let stamp = crate::pipe_times::on_ours().then(|| crate::pipe_times::begin(&host.list, label)).flatten();
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(State::default);
    // (The barrier at the end of the last record lies behind us.)
    state.scratch_used = 0;
    state.batch.clear();
    let mut recorded = false;
    for build in builds {
        match build {
            Build::Bottom { dest, flags, geometries } => {
                let geometries: &Vec<Geometry> = &geometries.iter().map(as_read).collect();
                let mut descs = Vec::with_capacity(geometries.len());
                let mut triangles = 0u64;
                let mut whole = true;
                check_geometry(*dest, geometries);
                for g in geometries {
                    if g.kind != 0 || leave_format() == Some(g.vertex_format) {
                        whole = false;
                        break;
                    }
                    let vertex_len = u64::from(g.vertex_count.saturating_sub(1)) * g.vertex_stride + bytes_of(g.vertex_format);
                    let Some(vertices) = host_address(host, g.vertex_start, vertex_len) else {
                        whole = false;
                        break;
                    };
                    let index_len = u64::from(g.index_count) * index_bytes(g.index_format);
                    let indices = if g.index_count > 0 && g.index_buffer != 0 {
                        match host_address(host, g.index_buffer, index_len) {
                            Some(a) => a,
                            None => {
                                whole = false;
                                break;
                            }
                        }
                    } else {
                        0
                    };
                    let transform = if g.transform != 0 {
                        match host_address(host, g.transform, 48) {
                            Some(a) => a,
                            None => {
                                whole = false;
                                break;
                            }
                        }
                    } else {
                        0
                    };
                    triangles += u64::from(if g.index_count > 0 { g.index_count } else { g.vertex_count } / 3);
                    descs.push(D3D12_RAYTRACING_GEOMETRY_DESC {
                        Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES,
                        Flags: D3D12_RAYTRACING_GEOMETRY_FLAGS(g.flags as i32),
                        Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 {
                            Triangles: D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
                                Transform3x4: transform,
                                IndexFormat: if indices == 0 { DXGI_FORMAT_UNKNOWN } else { DXGI_FORMAT(g.index_format as i32) },
                                VertexFormat: DXGI_FORMAT(g.vertex_format as i32),
                                IndexCount: if indices == 0 { 0 } else { g.index_count },
                                VertexCount: g.vertex_count,
                                IndexBuffer: indices,
                                VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: vertices, StrideInBytes: g.vertex_stride },
                            },
                        },
                    });
                }
                if !whole || descs.is_empty() {
                    STATS[2].fetch_add(1, Relaxed);
                    continue;
                }
                let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_BOTTOM_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((flags & 0x1f & !PERFORM_UPDATE) as i32),
                    NumDescs: descs.len() as u32,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: descs.as_ptr() },
                };
                if build_one(state, &device, host, &list, *dest, &inputs) {
                    note_geometry(state, &device, *dest, geometries);
                    sample_vertices(state, &device, &list, *dest, geometries);
                    STATS[0].fetch_add(1, Relaxed);
                    STATS[3].fetch_add(triangles, Relaxed);
                    recorded = true;
                }
            }
            Build::Top { dest, flags, instances, source } => {
                sample_instances(state, &device, &list, *dest, *source, instances);
                // The bottom structures built in this list (or before) first.
                uav_barrier(&list);
                state.scratch_used = 0;
                state.batch.clear();
                let mut kept: Vec<u8> = Vec::with_capacity(instances.len());
                let mut entries: Vec<u32> = Vec::with_capacity(instances.len() / 64);
                // What the title's top levels hold (local diagnostics, once per title address).
                {
                    static TOLD: Mutex<Option<HashSet<u64>>> = Mutex::new(None);
                    let mut told = TOLD.lock().unwrap_or_else(|e| e.into_inner());
                    if told.get_or_insert_with(HashSet::new).insert(*dest) {
                        let n = instances.len() / 64;
                        let masks: Vec<u8> = instances.chunks_exact(64).map(|c| c[51]).collect();
                        let unmasked = masks.iter().filter(|&&m| m == 0).count();
                        let mut seen: HashSet<Vec<u8>> = HashSet::new();
                        let mut copies = 0;
                        for c in instances.chunks_exact(64) {
                            let mut key = c[..48].to_vec();
                            key.extend_from_slice(&c[56..64]);
                            if !seen.insert(key) {
                                copies += 1;
                            }
                        }
                        let mut by_mask: HashMap<u8, usize> = HashMap::new();
                        for m in &masks {
                            *by_mask.entry(*m).or_insert(0) += 1;
                        }
                        let mut by_mask: Vec<(u8, usize)> = by_mask.into_iter().collect();
                        by_mask.sort_by_key(|x| std::cmp::Reverse(x.1));
                        let f = |c: &[u8], k: usize| f32::from_le_bytes(c[4 * k..4 * k + 4].try_into().unwrap_or_default());
                        let mut odd = 0;
                        let mut far = 0;
                        let mut most = 0.0f32;
                        for c in instances.chunks_exact(64) {
                            let m: Vec<f32> = (0..12).map(|k| f(c, k)).collect();
                            let scale = [0, 1, 2, 4, 5, 6, 8, 9, 10].iter().map(|&k| m[k].abs()).fold(0.0f32, f32::max);
                            if m.iter().any(|x| !x.is_finite()) || scale > 1000.0 {
                                odd += 1;
                            }
                            most = most.max(scale);
                            if [3, 7, 11].iter().any(|&k| m[k].abs() > 100_000.0) {
                                far += 1;
                            }
                        }
                        tracing::info!("a top level at {dest:#x}: {odd} transforms not finite or past 1000 in scale (most {most}), {far} past 100 km");
                        tracing::info!(
                            "a top level at {dest:#x} of the title's: {n} instances, {unmasked} of mask 0, {copies} the same bottom level and transform as another; masks {:?}",
                            &by_mask[..by_mask.len().min(8)]
                        );
                    }
                }
                for chunk in instances.chunks_exact(64) {
                    let at = u64::from_le_bytes(chunk[56..64].try_into().unwrap_or_default());
                    // (an instance of mask 0 no ray takes: inactive, as the console's builder leaves it out)
                    let at = if chunk[51] == 0 { 0 } else { at };
                    // An instance whose bottom structure is not ours stays, inactive (no
                    // structure): the instances keep the title's numbers
                    // (`CommittedInstanceIndex` of the walks that give them back).
                    let ours = if at == 0 {
                        0
                    } else {
                        resolve(state, at).unwrap_or_else(|| {
                            STATS[5].fetch_add(1, Relaxed);
                            0
                        })
                    };
                    kept.extend_from_slice(&chunk[..56]);
                    kept.extend_from_slice(&ours.to_le_bytes());
                    entries.push(if ours == 0 { 0 } else { geometry_of(state, at) });
                }
                let n = (kept.len() / 64) as u32;
                let address = if n == 0 {
                    0
                } else {
                    let Some((gpu, data)) = host.scratch(kept.len() as u64) else {
                        STATS[6].fetch_add(1, Relaxed);
                        continue;
                    };
                    // SAFETY: scratch memory of the list of that many bytes.
                    unsafe { std::ptr::copy_nonoverlapping(kept.as_ptr(), data, kept.len()) };
                    gpu
                };
                let inputs = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
                    Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE_TOP_LEVEL,
                    Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS((flags & 0x1f & !PERFORM_UPDATE) as i32),
                    NumDescs: n,
                    DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
                    Anonymous: D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: address },
                };
                if build_one(state, &device, host, &list, *dest, &inputs) {
                    if let Ok(plain) = device.cast::<ID3D12Device>() {
                        note_scene(state, &plain, *dest);
                    }
                    if let Some(s) = state.scenes.iter_mut().find(|s| s.title == *dest)
                        && s.instances != entries
                    {
                        s.instances = entries;
                        state.tables_stale = true;
                    }
                    STATS[1].fetch_add(1, Relaxed);
                    STATS[4].fetch_add(u64::from(n), Relaxed);
                    recorded = true;
                }
            }
        }
    }
    if recorded {
        uav_barrier(&list);
        copy_counters(state, &list);
    }
    drop(guard);
    crate::pipe_times::end(&host.list, stamp);
    say();
    recorded
}

/// One build into the structure of ours for `dest`.
fn build_one(
    state: &mut State,
    device: &ID3D12Device5,
    host: &HostList,
    list: &ID3D12GraphicsCommandList4,
    dest: u64,
    inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS,
) -> bool {
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: a description of live geometry descriptions.
    let began = std::time::Instant::now();
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(inputs, &mut info) };
    CPU[4].fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
    if info.ResultDataMaxSizeInBytes == 0 {
        STATS[6].fetch_add(1, Relaxed);
        return false;
    }
    let plain: ID3D12Device = match device.cast() {
        Ok(d) => d,
        Err(_) => return false,
    };
    // A structure built twice since the last barrier: the first build done first.
    if !state.batch.insert(dest) {
        uav_barrier(list);
        state.scratch_used = 0;
        state.batch.clear();
        state.batch.insert(dest);
    }
    let (Some(target), Some((scratch_buffer, scratch_gpu))) =
        (structure(state, &plain, host, dest, info.ResultDataMaxSizeInBytes), scratch(state, &plain, host, list, info.ScratchDataSizeInBytes))
    else {
        STATS[6].fetch_add(1, Relaxed);
        return false;
    };
    let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
        DestAccelerationStructureData: target,
        Inputs: *inputs,
        SourceAccelerationStructureData: 0,
        ScratchAccelerationStructureData: scratch_gpu,
    };
    // SAFETY: an open list; the structure, scratch and inputs are live.
    unsafe { list.BuildRaytracingAccelerationStructure(&desc, None) };
    host.keep(&scratch_buffer);
    true
}
