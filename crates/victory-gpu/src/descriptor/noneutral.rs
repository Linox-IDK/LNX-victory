//! Tiny real stand-ins (`VICTORY_NO_NEUTRAL=2`): a slot whose texture has no
//! room on the card yet shows a tiny copy of its own texture (its smallest
//! level of at most 16 texels a side, detiled on the CPU into a
//! write-combined texture in the PC's memory) instead of the gray stand-in.
//! Ported from Darner (TrustNo1, GPL-3.0-or-later), trimmed to the tiny copy.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Interface;

use super::View;

/// Whether waiting slots get a tiny copy of their own texture
/// (`VICTORY_NO_NEUTRAL=2`).
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var("VICTORY_NO_NEUTRAL").is_ok_and(|v| v.trim() == "2");
        if on {
            tracing::info!("textures: slots waiting for room show a tiny copy of their own texture (VICTORY_NO_NEUTRAL=2)");
        }
        on
    })
}

struct Counters {
    tiny_made: AtomicU64,
    tiny_cached: AtomicU64,
    tiny_zeros: AtomicU64,
    no_tiny: [AtomicU64; NO_TINY],
}

static COUNTS: Counters = Counters {
    tiny_made: AtomicU64::new(0),
    tiny_cached: AtomicU64::new(0),
    tiny_zeros: AtomicU64::new(0),
    no_tiny: [const { AtomicU64::new(0) }; NO_TINY],
};

/// Logs the counts at power-of-two tiny copies made.
fn report() {
    let made = COUNTS.tiny_made.load(Relaxed);
    if made.is_power_of_two() && made >= 16 {
        let no: Vec<u64> = COUNTS.no_tiny.iter().map(|c| c.load(Relaxed)).collect();
        tracing::info!(
            "textures: tiny copies made {made}, reused {}, of zeros {}; none made (not texture, dimension, layout, xor, format, slices, too big, unmapped, zeros, not made, view): {no:?}",
            COUNTS.tiny_cached.load(Relaxed),
            COUNTS.tiny_zeros.load(Relaxed),
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum NoTiny {
    NotTexture,
    Dimension,
    Layout,
    Xor,
    Format,
    Slices,
    TooBig,
    Unmapped,
    /// (No longer: all-zero memory is what the texture holds, its tiny
    /// copy is made. Kept for the line's columns.)
    #[allow(dead_code)]
    Zeros,
    NotMade,
    /// Made, but no view of it D3D12 takes ([`stand_in_srv`]).
    View,
}

const NO_TINY: usize = 11;

/// The largest side of a tiny copy, in texels.
pub(crate) const TINY_TEXELS: u32 = 16;
/// The most array slices (cube faces) a tiny copy has.
pub(crate) const MOST_SLICES: u32 = 256;
/// The most title memory read at once for one: a single 2D texture reads
/// only the start of its memory (its smallest levels lie there), an array
/// all of it; else ([`gather`]) the span a slice's level lies in.
const MOST_READ: u64 = 1 << 20;
/// The most title memory [`gather`] reads for one tiny copy.
const MOST_GATHER: u64 = 4 << 20;

/// The level of a `width` x `height` texture of `mips` levels a tiny copy is
/// made of: the largest whose sides are at most [`TINY_TEXELS`], else the
/// last.
/// The tiny level (as `tiny_level`) of a texture `depth` deep (3D; else 1).
pub(crate) fn tiny_level_of(width: u32, height: u32, depth: u32, mips: u32) -> u32 {
    let last = mips.max(1) - 1;
    let fits = |l: u32| [width, height, depth].iter().all(|&s| (s >> l).max(1) <= TINY_TEXELS);
    (0..=last).find(|&l| fits(l)).unwrap_or(last)
}

/// SRV dimensions (the title's view words' second word).
const TEXTURE1D: u32 = 2;
const TEXTURE1D_ARRAY: u32 = 3;
const TEXTURE2D: u32 = 4;
const TEXTURE2D_ARRAY: u32 = 5;
const TEXTURE3D: u32 = 8;
const TEXTURECUBE: u32 = 9;
const TEXTURECUBE_ARRAY: u32 = 10;

/// The array slices of the texture a view of dimension `dimension` reads
/// (`first`, `count` from its words), of a texture of `slices`: the first
/// slice and how many the tiny copy holds, or why none.
pub(crate) fn tiny_slices(dimension: u32, first: u32, count: u32, slices: u32) -> Result<(u32, u32), NoTiny> {
    let (first, count) = match dimension {
        TEXTURE2D => (0, 1),
        TEXTURE2D_ARRAY => (first, count.min(slices.saturating_sub(first))),
        TEXTURECUBE => (0, 6),
        // (`first` a face, `count` cubes.)
        TEXTURECUBE_ARRAY => (first, count.saturating_mul(6).min(slices.saturating_sub(first))),
        _ => return Err(NoTiny::Dimension),
    };
    if count == 0 || first + count > slices {
        return Err(NoTiny::Slices);
    }
    if count > MOST_SLICES || (dimension == TEXTURECUBE_ARRAY && !count.is_multiple_of(6)) {
        return Err(NoTiny::Slices);
    }
    Ok((first, count))
}

/// Level `level` of slices `first..first + count` of a texture in `layout`
/// (3D: its depth slices, `first` 0), element by element through
/// [`victory_formats::texture::Layout::offset`]: any layout it addresses (the
/// XOR modes, arrays too large to read whole, 3D). `read(offset, bytes)`
/// fills `bytes` from the texture's memory at `offset`, false if it cannot
/// (memory not mapped). Linear rows of the level's elements, a slice after
/// the other.
pub(crate) fn gather(
    layout: &victory_formats::texture::Layout,
    level: u32,
    first: u32,
    count: u32,
    mut read: impl FnMut(u64, &mut [u8]) -> bool,
) -> Result<Vec<u8>, NoTiny> {
    let m = *layout.mips.get(level as usize).ok_or(NoTiny::Layout)?;
    let eb = layout.desc.element_bytes as usize;
    let elements = m.width as usize * m.height as usize;
    let plane = elements * eb;
    let mut out = vec![0u8; plane * count as usize];
    let mut offsets = Vec::with_capacity(elements);
    let mut span = Vec::new();
    let mut total = 0u64;
    for s in 0..count {
        offsets.clear();
        for y in 0..m.height {
            for x in 0..m.width {
                let at = layout.offset(level, x, y, first + s).map_err(|e| match e {
                    victory_formats::texture::Error::Unsupported => NoTiny::Xor,
                    _ => NoTiny::Layout,
                })?;
                offsets.push(at);
            }
        }
        let lo = offsets.iter().copied().min().ok_or(NoTiny::Layout)?;
        let hi = offsets.iter().copied().max().ok_or(NoTiny::Layout)? + eb as u64;
        total += hi - lo;
        if hi - lo > MOST_READ || total > MOST_GATHER {
            return Err(NoTiny::TooBig);
        }
        span.clear();
        span.resize((hi - lo) as usize, 0);
        if !read(lo, &mut span) {
            return Err(NoTiny::Unmapped);
        }
        let out = &mut out[s as usize * plane..(s as usize + 1) * plane];
        for (i, &at) in offsets.iter().enumerate() {
            let at = (at - lo) as usize;
            out[i * eb..(i + 1) * eb].copy_from_slice(&span[at..at + eb]);
        }
    }
    Ok(out)
}

/// The texture a texture view is of and the view's words.
fn view_words(view: &View) -> Result<(crate::object::This, [u32; 10]), NoTiny> {
    match view {
        View::Shader(r, Some(words)) if *r != 0 => Ok((*r as crate::object::This, *words)),
        View::Shader(r, None) if *r != 0 => {
            let this = *r as crate::object::This;
            Ok((this, crate::resource::own_view_words(this).ok_or(NoTiny::NotTexture)?))
        }
        View::Placed(false, resource, desc) if resource[0] != 1 => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            let this = crate::resource::texture_at(address, resource).ok_or(NoTiny::NotTexture)?;
            Ok((this, desc[..10].try_into().map_err(|_| NoTiny::NotTexture)?))
        }
        _ => Err(NoTiny::NotTexture),
    }
}

/// A tiny copy made, by what it was made of: the title memory and its
/// description, the view's format and slices; the digest of its bytes and
/// the frame they were last read in.
type Key = (u64, [u32; 4], u32, u32, u32);
static CACHE: Mutex<Option<std::collections::HashMap<Key, (ID3D12Resource, u64, u64)>>> = Mutex::new(None);
static CACHE_ORDER: Mutex<std::collections::VecDeque<Key>> = Mutex::new(std::collections::VecDeque::new());
const CACHE_MOST: usize = 8192;
/// Frames a tiny copy is shown as made before its texture is read again.
const FRESH_FRAMES: u64 = 600;
/// The most tiny copies read (made or checked) a frame.
const MOST_A_FRAME: u32 = 64;

/// The tiny copy of the texture `view` shows, its view written at `at`
/// ([`self`] (b)); the resource the slot keeps.
pub(crate) fn tiny_view(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Result<ID3D12Resource, NoTiny> {
    // What this view gave last ([`MEMO`]): a waiting slot asks again at
    // every draw, and the lookups behind a tiny copy cost the CPU far more
    // than the frame has (preparing 40 -> 90..370 ms on an 8 GB card).
    let memo_key = match view {
        View::Shader(r, words) if *r != 0 => Some((*r as u64, words.unwrap_or([u32::MAX; 10]))),
        View::Placed(false, resource, desc) if resource[0] != 1 => {
            let address = u64::from(desc[10]) | u64::from(desc[11]) << 32;
            desc[..10].try_into().ok().map(|w| (address, w))
        }
        _ => None,
    };
    let Some(memo_key) = memo_key else {
        COUNTS.no_tiny[NoTiny::NotTexture as usize].fetch_add(1, Relaxed);
        return Err(NoTiny::NotTexture);
    };
    let frame = crate::frame::current();
    let known = {
        let memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        memo.as_ref().and_then(|m| m.get(&memo_key)).filter(|(_, _, f)| frame.saturating_sub(*f) < FRESH_FRAMES).cloned()
    };
    if let Some((was, words, _)) = known {
        return match was {
            Some(tiny) => {
                let host = crate::host::host().ok_or(NoTiny::NotMade)?;
                let format = crate::resource::pc_format(words[0]);
                if stand_in_view(&host.device, &tiny, words[1], format, words[2], at) { Ok(tiny) } else { Err(NoTiny::View) }
            }
            None => Err(NoTiny::NotMade),
        };
    }
    let made = make_tiny(view, at);
    if let Err(why) = made {
        COUNTS.no_tiny[why as usize].fetch_add(1, Relaxed);
    }
    // (Over the frame's budget: not remembered, asked again next frame.)
    if made.as_ref().err() != Some(&NoTiny::NotMade) {
        let words = view_words(view).map(|(_, w)| w).unwrap_or([0; 10]);
        let mut memo = MEMO.lock().unwrap_or_else(|e| e.into_inner());
        let memo = memo.get_or_insert_with(Default::default);
        if memo.len() >= MEMO_MOST {
            memo.clear();
        }
        memo.insert(memo_key, (made.as_ref().ok().cloned(), words, frame));
    }
    made
}

/// The last answer of [`tiny_view`] by view (its resource or memory, its
/// words): the tiny copy or none, the view's words, the frame.
type Memo = std::collections::HashMap<(u64, [u32; 10]), (Option<ID3D12Resource>, [u32; 10], u64)>;
static MEMO: Mutex<Option<Memo>> = Mutex::new(None);
const MEMO_MOST: usize = 1 << 16;

fn make_tiny(view: &View, at: D3D12_CPU_DESCRIPTOR_HANDLE) -> Result<ID3D12Resource, NoTiny> {
    use victory_formats::texture::Dimension;
    let (this, words) = view_words(view)?;
    let dimension = words[1];
    let volume = dimension == TEXTURE3D;
    if !volume && !matches!(dimension, TEXTURE2D | TEXTURE2D_ARRAY | TEXTURECUBE | TEXTURECUBE_ARRAY) {
        return Err(NoTiny::Dimension);
    }
    let (layout, memory, _) = crate::resource::title_texture(this).ok_or(NoTiny::Layout)?;
    let want = if volume { Dimension::Tex3d } else { Dimension::Tex2d };
    if layout.desc.samples != 1 || layout.desc.dimension != want {
        return Err(NoTiny::Layout);
    }
    let xor = layout.desc.swizzle.xor();
    if !layout.addressable() {
        return Err(if xor { NoTiny::Xor } else { NoTiny::Layout });
    }
    let format = crate::resource::pc_format(words[0]);
    let element = (u64::from(layout.desc.element_bytes), u64::from(layout.desc.block));
    if format == 0 || format > 99 || crate::resource::element(format) != Some(element) {
        return Err(NoTiny::Format);
    }
    if !stand_in_format_ok(format) {
        return Err(NoTiny::Format);
    }
    let depth = if volume { layout.desc.depth } else { 1 };
    let level = tiny_level_of(layout.desc.width, layout.desc.height, depth, layout.desc.mips);
    let m = *layout.mips.get(level as usize).ok_or(NoTiny::Layout)?;
    // The view's slices: words 4.. after format, dimension, mapping, pad:
    // a 2D array's most detailed mip, mips, first slice, size; a cube
    // array's most detailed mip, mips, first face, cubes. 3D: the level's
    // depth slices.
    let (first, count) = if volume { (0, m.depth) } else { tiny_slices(dimension, words[6], words[7], layout.slices)? };
    let key: Key = (memory as u64, [layout.desc.width, layout.desc.height, layout.desc.mips, layout.slices], format, first, count);
    let width = m.width * layout.desc.block;
    let height = m.height * layout.desc.block;
    let host = crate::host::host().ok_or(NoTiny::NotMade)?;
    let frame = crate::frame::current();
    // Read already this frame (each draw's table copy asks again): as it was.
    let fresh = {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        // A tiny copy is a blur of the texture: read again only every
        // `FRESH_FRAMES` (every draw asking anew cost 4 fps on 8 GB cards).
        cache.as_ref().and_then(|c| c.get(&key)).filter(|(_, _, f)| frame.saturating_sub(*f) < FRESH_FRAMES).map(|(t, _, _)| t.clone())
    };
    if let Some(tiny) = fresh {
        COUNTS.tiny_cached.fetch_add(1, Relaxed);
        return if stand_in_view(&host.device, &tiny, dimension, format, words[2], at) { Ok(tiny) } else { Err(NoTiny::View) };
    }
    // At most `MOST_A_FRAME` read a frame; past it, the gray stand-in.
    {
        static BUDGET: Mutex<(u64, u32)> = Mutex::new((0, 0));
        let mut b = BUDGET.lock().unwrap_or_else(|e| e.into_inner());
        if b.0 != frame {
            *b = (frame, 0);
        }
        if b.1 >= MOST_A_FRAME {
            return Err(NoTiny::NotMade);
        }
        b.1 += 1;
    }
    let eb = layout.desc.element_bytes as usize;
    let row = m.width as usize * eb;
    let plane = row * m.height as usize;
    let whole = if layout.slices == 1 { layout.bytes_from(level) } else { layout.size };
    let linear = if !xor && !volume && !layout.thick && whole <= MOST_READ {
        let read = whole as usize;
        if crate::texture::mapped_bytes(memory as *const u8, read) < read as u64 {
            return Err(NoTiny::Unmapped);
        }
        let mut tiled = vec![0u8; read];
        if !crate::host::read_into(memory as *const u8, &mut tiled) {
            return Err(NoTiny::Unmapped);
        }
        let mut linear = vec![0u8; plane * count as usize];
        for s in 0..count {
            let out = &mut linear[s as usize * plane..(s as usize + 1) * plane];
            layout.detile(&tiled, level, first + s, out, row, plane).map_err(|_| NoTiny::Layout)?;
        }
        linear
    } else {
        gather(&layout, level, first, count, |offset, bytes| {
            let at = (memory as *const u8).wrapping_add(offset as usize);
            crate::texture::mapped_bytes(at, bytes.len()) >= bytes.len() as u64 && crate::host::read_into(at, bytes)
        })?
    };
    if linear.iter().all(|&b| b == 0) {
        // Not streamed in yet, or black: zeros are what the texture holds
        // now, and what the console reads.
        COUNTS.tiny_zeros.fetch_add(1, Relaxed);
    }
    let digest = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        linear.hash(&mut h);
        h.finish()
    };
    let cached = {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.as_mut().and_then(|c| c.get_mut(&key)).filter(|(_, d, _)| *d == digest).map(|entry| {
            entry.2 = frame;
            entry.0.clone()
        })
    };
    let tiny = match cached {
        Some(t) => {
            COUNTS.tiny_cached.fetch_add(1, Relaxed);
            t
        }
        None => {
            let shape = if volume { Shape::Volume } else { Shape::Flat };
            let t = cpu_texture(&host.device, shape, width, height, count, format, &linear, row, plane).ok_or(NoTiny::NotMade)?;
            COUNTS.tiny_made.fetch_add(1, Relaxed);
            report();
            let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
            let cache = cache.get_or_insert_with(Default::default);
            if cache.insert(key, (t.clone(), digest, frame)).is_none() {
                let mut order = CACHE_ORDER.lock().unwrap_or_else(|e| e.into_inner());
                order.push_back(key);
                while order.len() > CACHE_MOST {
                    if let Some(old) = order.pop_front() {
                        // (Slots that show it keep it alive.)
                        cache.remove(&old);
                    }
                }
            }
            t
        }
    };
    if stand_in_view(&host.device, &tiny, dimension, format, words[2], at) { Ok(tiny) } else { Err(NoTiny::View) }
}

/// Whether a stand-in (tiny or zero copy) can be made in `format`: a PC
/// format (after `pc_format`) the host knows the size of, no depth format, none of the
/// two-plane depth-stencil families (their stencil views need plane 1,
/// which a cube, 3D or 1D view has no field for; a null view reads the
/// same zeros).
pub(crate) fn stand_in_format_ok(format: u32) -> bool {
    format != 0
        // (The title's own formats past 115 have no PC texture.)
        && format <= 115
        && crate::resource::element(format).is_some()
        && !crate::resource::DEPTH_FORMATS.iter().any(|&(typed, _)| typed == format)
        && !matches!(format, 19..=22 | 44..=47)
}

/// Stand-in views refused by [`stand_in_srv`] since the start: the slot
/// goes on down the chain (kept, zero copy, neutral) instead.
pub(crate) static REFUSED_VIEWS: AtomicU64 = AtomicU64::new(0);

/// D3D12 format support (`Support1`) of `format` on the host's card, asked
/// once per format.
fn format_support(device: &ID3D12Device, format: u32) -> u32 {
    const UNASKED: u32 = u32::MAX;
    static SUPPORT: [std::sync::atomic::AtomicU32; 192] = [const { std::sync::atomic::AtomicU32::new(UNASKED) }; 192];
    let Some(slot) = SUPPORT.get(format as usize) else { return 0 };
    let known = slot.load(Relaxed);
    if known != UNASKED {
        return known;
    }
    let mut data = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: DXGI_FORMAT(format as i32), ..Default::default() };
    // SAFETY: a plain query into a structure of its size.
    let asked = unsafe {
        device.CheckFeatureSupport(
            D3D12_FEATURE_FORMAT_SUPPORT,
            std::ptr::from_mut(&mut data).cast(),
            std::mem::size_of::<D3D12_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
        )
    };
    let support = if asked.is_ok() { data.Support1.0 as u32 } else { 0 };
    slot.store(support, Relaxed);
    support
}

/// Whether `mapping` is a component mapping D3D12 takes: four 3-bit
/// components of at most 5 (`FORCE_VALUE_1`) and the always-set bit 12,
/// nothing above it.
pub(crate) fn mapping_ok(mapping: u32) -> bool {
    mapping >> 12 == 1 && (0..4).all(|c| (mapping >> (3 * c)) & 7 <= 5)
}

/// The view of the stand-in described by `desc` (a tiny or zero copy) for
/// a title view of `dimension`, `format` and `mapping`, checked against
/// every rule of `CreateShaderResourceView` the stand-ins can break (an
/// invalid view removes the device, DXGI_ERROR_INVALID_CALL): a typed
/// format that can be sampled in that dimension, of the texture's own
/// format or typeless family, no two-plane format, the texture's dimension,
/// one sample, square sides and whole cubes for a cube, the slices it has;
/// a component mapping D3D12 does not take is the default one. `None`:
/// no view can be made of it.
pub(crate) fn stand_in_srv(
    device: &ID3D12Device,
    desc: &D3D12_RESOURCE_DESC,
    dimension: u32,
    format: u32,
    mapping: u32,
) -> Option<D3D12_SHADER_RESOURCE_VIEW_DESC> {
    const TEX1D: u32 = 0x10;
    const TEX2D: u32 = 0x20;
    const TEX3D: u32 = 0x40;
    const CUBE: u32 = 0x80;
    const SHADER_LOAD: u32 = 0x100;
    if !stand_in_format_ok(format) {
        return None;
    }
    let own = desc.Format.0 as u32;
    if own != format && own != crate::resource::family(format) {
        return None;
    }
    if matches!(own, 19..=22 | 44..=47) || desc.SampleDesc.Count != 1 || desc.MipLevels < 1 {
        return None;
    }
    let slices = if desc.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D { 1 } else { u32::from(desc.DepthOrArraySize) };
    let (needs, wants) = match dimension {
        TEXTURE1D | TEXTURE1D_ARRAY => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, TEX1D),
        TEXTURE2D | TEXTURE2D_ARRAY => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, TEX2D),
        TEXTURE3D => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, TEX3D),
        TEXTURECUBE | TEXTURECUBE_ARRAY => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, CUBE),
        _ => return None,
    };
    if desc.Dimension != needs || slices == 0 {
        return None;
    }
    if wants == CUBE && (desc.Width != u64::from(desc.Height) || slices < 6 || !slices.is_multiple_of(6)) {
        return None;
    }
    if format_support(device, format) & (wants | SHADER_LOAD) != wants | SHADER_LOAD {
        return None;
    }
    let mapping = if mapping_ok(mapping) { mapping } else { 0 };
    Some(tiny_srv(dimension, format, mapping, slices))
}

/// Writes at `at` the view of the stand-in `texture` (a tiny or zero copy,
/// [`cpu_texture`]) for a title view of `dimension`, `format` and
/// `mapping`, if [`stand_in_srv`] allows one; false: not written (counted,
/// [`REFUSED_VIEWS`]).
pub(crate) fn stand_in_view(
    device: &ID3D12Device,
    texture: &ID3D12Resource,
    dimension: u32,
    format: u32,
    mapping: u32,
    at: D3D12_CPU_DESCRIPTOR_HANDLE,
) -> bool {
    // SAFETY: a plain query.
    let desc = unsafe { texture.GetDesc() };
    let Some(srv) = stand_in_srv(device, &desc, dimension, format, mapping) else {
        REFUSED_VIEWS.fetch_add(1, Relaxed);
        return false;
    };
    // SAFETY: a slot of our heap, a live texture the view was checked
    // against.
    unsafe { device.CreateShaderResourceView(texture, Some(&srv), at) };
    true
}

/// The view of a tiny copy of `count` slices for a title view of
/// `dimension`, `format` and component `mapping`.
pub(crate) fn tiny_srv(dimension: u32, format: u32, mapping: u32, count: u32) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
    let (view_dimension, anonymous) = match dimension {
        TEXTURE1D => (
            D3D12_SRV_DIMENSION_TEXTURE1D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture1D: D3D12_TEX1D_SRV { MipLevels: 1, ..Default::default() } },
        ),
        TEXTURE1D_ARRAY => (
            D3D12_SRV_DIMENSION_TEXTURE1DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture1DArray: D3D12_TEX1D_ARRAY_SRV { MipLevels: 1, ArraySize: count, ..Default::default() },
            },
        ),
        TEXTURE2D => (
            D3D12_SRV_DIMENSION_TEXTURE2D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        ),
        TEXTURE2D_ARRAY => (
            D3D12_SRV_DIMENSION_TEXTURE2DARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2DArray: D3D12_TEX2D_ARRAY_SRV { MipLevels: 1, ArraySize: count, ..Default::default() },
            },
        ),
        TEXTURE3D => (
            D3D12_SRV_DIMENSION_TEXTURE3D,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture3D: D3D12_TEX3D_SRV { MipLevels: 1, ..Default::default() } },
        ),
        TEXTURECUBE => (
            D3D12_SRV_DIMENSION_TEXTURECUBE,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 { TextureCube: D3D12_TEXCUBE_SRV { MipLevels: 1, ..Default::default() } },
        ),
        _ => (
            D3D12_SRV_DIMENSION_TEXTURECUBEARRAY,
            D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                TextureCubeArray: D3D12_TEXCUBE_ARRAY_SRV { MipLevels: 1, NumCubes: count / 6, ..Default::default() },
            },
        ),
    };
    D3D12_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT(format as i32),
        ViewDimension: view_dimension,
        Shader4ComponentMapping: if mapping == 0 { D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING } else { mapping },
        Anonymous: anonymous,
    }
}

/// What a texture the CPU writes is ([`cpu_texture`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Shape {
    /// 2D, `count` array slices.
    Flat,
    /// 3D, `count` deep.
    Volume,
    /// 1D, `count` array slices (`height` 1).
    Line,
}

/// A one-level texture of `shape` and `count` slices in memory the CPU
/// writes (a custom heap: write-combined pages in the PC's memory), filled
/// with `linear` (`row` bytes a row of elements, `plane` a slice) before
/// this returns: nothing on the card has to run before a shader reads it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn cpu_texture(
    device: &ID3D12Device,
    shape: Shape,
    width: u32,
    height: u32,
    count: u32,
    format: u32,
    linear: &[u8],
    row: usize,
    plane: usize,
) -> Option<ID3D12Resource> {
    // The two-plane depth-stencil families: asking the size of one at the
    // small alignment removes the device (DXGI_ERROR_INVALID_CALL, "Alignment
    // cannot be 4096 for planar formats"), and no stand-in is made of them.
    if matches!(format, 19..=22 | 44..=47) {
        return None;
    }
    // Nothing the runtime refuses (with an error, and a debug layer error):
    // 96-bit formats cannot be mapped, a format in a dimension the card has
    // no texture of (block-compressed 1D, some 3D), sides not whole blocks
    // (the two-texel packed formats are 2 wide).
    let wants = match shape {
        Shape::Line => 0x10,
        Shape::Flat => 0x20,
        Shape::Volume => 0x40,
    };
    let (block_width, block_height) = match format {
        68 | 69 => (2, 1),
        f => crate::resource::element(f).map_or((1, 1), |(_, b)| (b as u32, b as u32)),
    };
    if matches!(format, 5..=8)
        || format_support(device, format) & wants == 0
        || !width.max(1).is_multiple_of(block_width)
        || (shape != Shape::Line && !height.max(1).is_multiple_of(block_height))
    {
        return None;
    }
    let heap = D3D12_HEAP_PROPERTIES {
        Type: D3D12_HEAP_TYPE_CUSTOM,
        CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
        MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
        ..Default::default()
    };
    let (dimension, height) = match shape {
        Shape::Flat => (D3D12_RESOURCE_DIMENSION_TEXTURE2D, height.max(1)),
        Shape::Volume => (D3D12_RESOURCE_DIMENSION_TEXTURE3D, height.max(1)),
        Shape::Line => (D3D12_RESOURCE_DIMENSION_TEXTURE1D, 1),
    };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: dimension,
        Width: u64::from(width.max(1)),
        Height: height,
        DepthOrArraySize: u16::try_from(count.max(1)).ok()?,
        MipLevels: 1,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = placed(device, &heap, &desc);
    // SAFETY: plain creation; the texture is ours alone until it is
    // returned, written whole by the CPU under its mapping.
    unsafe {
        if made.is_none() {
            device
                .CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made)
                .ok()?;
        }
        let made = made?;
        let none = D3D12_RANGE { Begin: 0, End: 0 };
        // A 3D texture is one subresource, its depth slices `plane` apart.
        let (subresources, each) = if shape == Shape::Volume { (1, plane * count as usize) } else { (count, plane) };
        for s in 0..subresources {
            let bytes = linear.get(s as usize * each..(s as usize + 1) * each)?;
            made.Map(s, Some(&none), None).ok()?;
            let written = made.WriteToSubresource(s, None, bytes.as_ptr().cast(), row as u32, plane as u32);
            made.Unmap(s, None);
            written.ok()?;
        }
        Some(made)
    }
}

/// Bytes of one heap tiny copies are placed in, one after the other
/// ([`placed`]).
const HEAP_BYTES: u64 = 4 << 20;

/// The heap tiny copies are placed in now, and the bytes of it taken.
/// (Of the device it was made on: a heap is never used on another.)
static HEAP: Mutex<Option<(ID3D12Heap, u64, usize)>> = Mutex::new(None);

/// A tiny copy placed at 4 KiB in a heap of CPU-written memory (a committed
/// texture takes 64 KiB and some hundred microseconds to make). Memory is
/// never placed twice: a full heap is let go, and goes when the last
/// texture placed in it does (each holds it). `None`: not so (too big for
/// the small alignment, or refused); made committed instead.
fn placed(device: &ID3D12Device, heap: &D3D12_HEAP_PROPERTIES, desc: &D3D12_RESOURCE_DESC) -> Option<ID3D12Resource> {
    let mut desc = *desc;
    desc.Alignment = u64::from(D3D12_SMALL_RESOURCE_PLACEMENT_ALIGNMENT);
    // SAFETY: plain queries and creation.
    unsafe {
        let info = device.GetResourceAllocationInfo(0, &[desc]);
        if info.Alignment != desc.Alignment || info.SizeInBytes > 64 << 10 {
            return None;
        }
        let size = info.SizeInBytes.next_multiple_of(desc.Alignment);
        let mut held = HEAP.lock().unwrap_or_else(|e| e.into_inner());
        let on = device.as_raw() as usize;
        if held.as_ref().is_none_or(|&(_, used, of)| of != on || used + size > HEAP_BYTES) {
            let mut made: Option<ID3D12Heap> = None;
            device
                .CreateHeap(
                    &D3D12_HEAP_DESC {
                        SizeInBytes: HEAP_BYTES,
                        Properties: *heap,
                        Alignment: 0,
                        Flags: D3D12_HEAP_FLAG_DENY_BUFFERS | D3D12_HEAP_FLAG_DENY_RT_DS_TEXTURES,
                    },
                    &mut made,
                )
                .ok()?;
            *held = Some((made?, 0, on));
        }
        let (h, used, _) = held.as_ref()?;
        let (h, at): (ID3D12Heap, u64) = (h.clone(), *used);
        let mut made: Option<ID3D12Resource> = None;
        device.CreatePlacedResource(&h, at, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made).ok()?;
        if let Some((_, used, _)) = held.as_mut() {
            *used += size;
        }
        made
    }
}
