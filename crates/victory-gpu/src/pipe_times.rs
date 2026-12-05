//! Local diagnostics (`VICTORY_PIPE_TIMES=1`): how long the card works on
//! each program, by timestamps around each dispatch and draw, summed and
//! logged every 10 seconds as milliseconds a frame, the 25 longest first.
//!
//! A slot of the timestamp ring is read again only when the ring comes round
//! to it (65,536 dispatches and draws on, many frames): its submission has
//! long been done by then. Overlapping work is counted where its timestamps
//! fall, so the sums are a guide, not a split of the card's time.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

/// Timestamp pairs in the ring (few with only our own work, which comes round to a slot
/// many frames later all the same).
fn slots() -> usize {
    if on() { 1 << 16 } else { 1024 }
}

struct Times {
    heap: ID3D12QueryHeap,
    back: ID3D12Resource,
    /// The mapped results: two ticks a slot.
    data: usize,
    /// The program each slot was last used for.
    owner: Vec<Option<u32>>,
    next: usize,
    names: Vec<String>,
    index: HashMap<String, u32>,
    /// Ticks and uses by program, since the last line.
    sums: Vec<(u64, u64)>,
    ticks_per_ms: f64,
    said: std::time::Instant,
    frame: u64,
}

// SAFETY: free-threaded objects and a mapping only read behind the lock.
unsafe impl Send for Times {}

static TIMES: Mutex<Option<Option<Times>>> = Mutex::new(None);

/// `VICTORY_PIPE_TIMES=1`: every dispatch and draw.
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PIPE_TIMES").is_ok_and(|v| v.trim() == "1"))
}

/// `VICTORY_PIPE_TIMES=1` or `2` (only our own work: no timestamps between the title's
/// dispatches, which keep them from overlapping).
pub(crate) fn on_ours() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_PIPE_TIMES").is_ok_and(|v| matches!(v.trim(), "1" | "2")))
}

fn make() -> Option<Times> {
    let host = crate::host::host()?;
    let device = &host.device;
    let desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: (2 * slots()) as u32, NodeMask: 0 };
    let mut heap: Option<ID3D12QueryHeap> = None;
    let bytes = (16 * slots()) as u64;
    let props = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_READBACK, ..Default::default() };
    let rdesc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut back: Option<ID3D12Resource> = None;
    // SAFETY: plain object creation and the mapping of a readback buffer.
    unsafe {
        device.CreateQueryHeap(&desc, &mut heap).ok()?;
        device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &rdesc, D3D12_RESOURCE_STATE_COPY_DEST, None, &mut back).ok()?;
        let back = back?;
        let mut data = std::ptr::null_mut();
        back.Map(0, None, Some(&mut data)).ok()?;
        std::ptr::write_bytes(data.cast::<u8>(), 0, bytes as usize);
        let frequency = host.queue().GetTimestampFrequency().ok()? as f64;
        tracing::info!("VICTORY_PIPE_TIMES: the card's time per program, every 10 seconds");
        Some(Times {
            heap: heap?,
            back,
            data: data as usize,
            owner: vec![None; slots()],
            next: 0,
            names: Vec::new(),
            index: HashMap::new(),
            sums: Vec::new(),
            ticks_per_ms: frequency / 1000.0,
            said: std::time::Instant::now(),
            frame: crate::frame::current(),
        })
    }
}

/// Before work of `program` in `list`: the slot its end goes to.
pub(crate) fn begin(list: &ID3D12GraphicsCommandList, program: &str) -> Option<usize> {
    let mut guard = TIMES.lock().unwrap_or_else(|e| e.into_inner());
    let t = guard.get_or_insert_with(make).as_mut()?;
    let slot = t.next;
    t.next = (t.next + 1) % slots();
    if let Some(p) = t.owner[slot] {
        // SAFETY: inside the mapping; this slot's last use finished long ago.
        let (start, end) = unsafe {
            let at = (t.data as *const u64).add(2 * slot);
            (at.read_volatile(), at.add(1).read_volatile())
        };
        if end > start && start != 0 {
            let s = &mut t.sums[p as usize];
            s.0 += end - start;
            s.1 += 1;
        }
    }
    let id = match t.index.get(program) {
        Some(&i) => i,
        None => {
            let i = t.names.len() as u32;
            t.names.push(program.to_string());
            t.index.insert(program.to_string(), i);
            t.sums.push((0, 0));
            i
        }
    };
    t.owner[slot] = Some(id);
    // SAFETY: an open list; a query of our heap.
    unsafe { list.EndQuery(&t.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * slot) as u32) };
    say(t);
    Some(slot)
}

/// After the work [`begin`] stamped.
pub(crate) fn end(list: &ID3D12GraphicsCommandList, slot: Option<usize>) {
    let Some(slot) = slot else { return };
    let guard = TIMES.lock().unwrap_or_else(|e| e.into_inner());
    let Some(Some(t)) = guard.as_ref() else { return };
    // SAFETY: an open list; queries of our heap resolved into our buffer.
    unsafe {
        list.EndQuery(&t.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * slot + 1) as u32);
        list.ResolveQueryData(&t.heap, D3D12_QUERY_TYPE_TIMESTAMP, (2 * slot) as u32, 2, &t.back, (16 * slot) as u64);
    }
}

fn say(t: &mut Times) {
    if t.said.elapsed() < std::time::Duration::from_secs(10) {
        return;
    }
    let frame = crate::frame::current();
    let frames = frame.saturating_sub(t.frame).max(1) as f64;
    t.said = std::time::Instant::now();
    t.frame = frame;
    let mut all: Vec<(f64, u64, &str)> = t
        .sums
        .iter()
        .zip(&t.names)
        .filter(|(s, _)| s.1 > 0)
        .map(|(s, n)| (s.0 as f64 / t.ticks_per_ms / frames, s.1, n.as_str()))
        .collect();
    all.sort_by(|a, b| b.0.total_cmp(&a.0));
    let total: f64 = all.iter().map(|a| a.0).sum();
    let top: Vec<String> = all.iter().take(25).map(|(ms, n, name)| format!("{ms:.2} ms ({:.0}/frame) {name}", *n as f64 / frames)).collect();
    tracing::info!(frames, "the card's time per frame by program: {total:.1} ms in all; {}", top.join("; "));
    t.sums.fill((0, 0));
}
