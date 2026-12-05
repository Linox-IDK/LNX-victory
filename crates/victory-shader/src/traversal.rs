//! Ray-tracing traversal regions (local, native ray tracing, phase 2.3).
//!
//! The console's ray-walking programs walk AMD's structures in software: a
//! loop around `image_bvh_intersect_ray` (the node test), with a stack in
//! group memory, instance transforms read from the structure and a hit kept
//! in registers. A region is the outermost loop around a node test: one
//! entry (the IR gives every loop one), its ray as the first node test's
//! operands bring it in, the structure's descriptor likewise, and what the
//! loop leaves for the code after it. A region that only gives back a hit
//! and its distance (a shadow ray) can be one native ray query instead.
//!
//! Phase 2.4 does that for the regions [`KNOWN`] lists, with
//! `VICTORY_RT_NATIVE_TRACE=1`: a block in front of the region looks up the
//! host's own structure for the descriptor's address (phase 2.2) and, where
//! there is one, traces the ray there and goes on after the region with the
//! hit in the registers the region would have left it in. Where there is
//! none the region runs as before.
//!
//! A region that tests see-through candidates (it reads textures: the
//! console's own any-hit code) becomes a ray query loop instead: each
//! candidate `Proceed()` stops at runs a copy of that code, its reads of the
//! console's structure answered by the query (the candidate's distance,
//! instance id, hit group and geometry), and is committed where it accepts.

use std::collections::{HashMap, HashSet};

use crate::gfx10::{Fields, Operand};
use crate::ir::{self, EXEC, Program, Reg, Value};

/// A step of a host ray query in place of a traversal region
/// ([`ir::Inst::native`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Native {
    /// An opaque region's query at once; SCC says whether a host structure
    /// was found (else the region runs).
    Trace(NativeTrace),
    /// The host structure for the descriptor's address: SCC whether there is
    /// one, `scene` its number, `path` 1 if so (else 0).
    Find { base: [Src; 2], scene: Reg, path: Reg },
    /// `TraceRayInline` in the lanes that trace (the guard, `lanes`, a
    /// positive extent), which the compare's VCC holds.
    Begin {
        query: Query,
        origin: [Src; 3],
        direction: [Src; 3],
        tmin: Src,
        extent: Src,
        /// The instances it takes (`InstanceInclusionMask`, low 8 bits).
        mask: Src,
        scene: Reg,
        /// Nonzero if [`Native::Find`] found a structure.
        path: Reg,
        lanes: Option<Reg>,
    },
    /// `Proceed()`: the compare's VCC holds the lanes with a candidate.
    Proceed { query: Query },
    /// The candidate's values into these registers (a candidate is there).
    Candidate { query: Query, values: Vec<(Reg, Cand)> },
    /// The candidate committed where `accept` holds `when`.
    Commit { query: Query, accept: Reg, when: u32 },
    /// After the walk, in the lanes of the mask `traced`: the hit words and
    /// distance as [`NativeTrace`]'s, and what else the code after reads of
    /// the committed hit.
    End { query: Query, traced: Reg, hits: Vec<Reg>, distance: Option<Reg>, extra: Vec<(Reg, Out)>, all_hit: bool },
    /// After the region, a read of the structure for the committed hit: the
    /// query's value where `path` says the walk was native, the read's
    /// otherwise (`keep`: the console's walk is there; else 0). `scene`: the
    /// scene's number ([`Native::Find`]), for [`Cand::Vertex`].
    Committed { query: Query, what: Cand, path: Reg, scene: Reg, keep: bool },
    /// This instruction's registers get this value instead of what it reads
    /// (the structure's root, before a region whose walk is left out).
    Value(u32),
}

/// A ray query of a program: its number and `RAY_FLAG_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Query {
    pub id: u32,
    pub flags: u32,
}

/// A value of the candidate, as the console's code had it from the
/// structure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cand {
    /// Its distance (float bits).
    RayT,
    /// The instance's id (the descriptor's low 24 bits).
    InstanceId,
    /// The instance's contribution to the hit group index.
    HitGroup,
    /// The geometry's index, shifted up this far.
    GeometryIndex(u8),
    /// The triangle's index in its geometry.
    PrimitiveIndex,
    /// The instance's place among the top level's.
    InstanceIndex,
    Const(u32),
    /// A vertex of the triangle (the code's k-th of the three it reads, in
    /// program order): x, y, z in the bottom level's space (three dwords).
    Vertex(u8),
    /// The instance's object-to-world row (four dwords: its +0, +16, +32).
    ObjectToWorld(u8),
    /// The side the candidate was hit from, as the node test's denominator
    /// (or its reciprocal) has it: 1.0 front, -1.0 back (float bits).
    Facing,
    /// A barycentric numerator of the node test (k: 0 for the second
    /// vertex's weight, 1 for the third's): the barycentric times
    /// [`Cand::Facing`].
    Bary(u8),
    /// The node test's distance numerator: the distance times
    /// [`Cand::Facing`].
    TNum,
}

/// What the code after a walk reads of its committed hit, besides hit words
/// and distance ([`Native::End`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Out {
    /// The distance (float bits).
    RayT,
    /// The barycentrics (float bits).
    BaryU,
    BaryV,
    /// `HIT_KIND_TRIANGLE_FRONT_FACE` (0xFE) or back (0xFF).
    HitKind,
    /// 0: the walk's "gave up" flag (its step count past the limit), which a
    /// native walk never sets.
    Zero,
}

/// A ray query in place of an opaque traversal region: what its operands
/// are, by register or as constants, and what it writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeTrace {
    /// `RAY_FLAG_*`.
    pub flags: u32,
    pub origin: [Src; 3],
    pub direction: [Src; 3],
    /// The extent: hits from `tmin` up to it count.
    pub extent: Src,
    pub tmin: Src,
    /// The instances it takes (`InstanceInclusionMask`, low 8 bits).
    pub mask: Src,
    /// The structure descriptor's first two dwords (its address).
    pub base: [Src; 2],
    /// The lane mask of the lanes that trace (beyond EXEC).
    pub lanes: Option<Reg>,
    /// Registers set to 1 on a hit, else left as they were.
    pub hits: Vec<Reg>,
    /// Set to 1 if a host structure was found, else 0 ([`Native::Committed`]).
    pub path: Reg,
    /// A register set to the hit's distance on a hit, else left.
    pub distance: Option<Reg>,
    /// Every ray that finds a host structure hits (`VICTORY_RT_NATIVE_TRACE=2`).
    pub all_hit: bool,
}

/// An operand of [`NativeTrace`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Src {
    Reg(Reg),
    Const(u32),
}

/// A known region: its program and header. What it gives back is read off
/// the code after it ([`uses`]), checked by hand against the console's code
/// (the notes at [`KNOWN`]).
struct Spec {
    /// The 16 digits of the container's hash.
    shader: &'static str,
    /// The region's header offset.
    header: usize,
}

/// `RAY_FLAG_FORCE_OPAQUE | RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH |
/// RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES`.
const SHADOW: u32 = 1 | 4 | 0x200;

/// `RAY_FLAG_ACCEPT_FIRST_HIT_AND_END_SEARCH |
/// RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES`: a shadow ray whose see-through
/// candidates the console's own test decides.
const SHADOW_TESTED: u32 = 4 | 0x200;

/// `RAY_FLAG_SKIP_PROCEDURAL_PRIMITIVES`: the closest hit, see-through
/// candidates decided by the console's test.
const CLOSEST_TESTED: u32 = 0x200;

/// Scalar registers no console code names (codes past the machine's, from the
/// top): the native walk's own.
const OWN_SCENE: u8 = 250;
const OWN_SAVED: u8 = 251;
const OWN_TRACED: u8 = 252;
const OWN_CANDIDATES: u8 = 253;
const OWN_PATH: u8 = 254;

/// The regions replaced.
// 559d9f0184e15fe3, 0x14a8: a shadow ray per lane of s22 (the lanes of s84
// with a structure to walk), node pointer and descriptor scalar (the whole
// wave walks together). A hit sets v17 to the hit's word (nonzero) and v15
// to its distance (0x1ec0); after the loop only "v17 != 0" (or the step
// count v24 past 0xfffe) and v15 are read (0x20b8). v24 stays at its 0 from
// before the loop. Every other register the loop writes is dead there,
// back to its value from before the loop (v20, v28, v59), or read after the
// loop only in lanes the loop did not run.
//
// The distant (sun) shadows' plain rays are the same function: after the loop
// only the hit word ("!= 0", bit 2) and the step count are read, the extent
// is a constant 20.0 and no distance is kept.
// e8c962358d862e3f (RTDistantShadowTraceLeakPlug32), 0x0908: lanes of s78,
// hit word v31 (0x1500 reads it and the count v32).
// afeea48bbb9913ad (…LeakPlugTemporalUpsample4X32), 0x0978: lanes of s62,
// hit word v33 (0x15b8 reads it and the count v35).
//
// The distant shadows' see-through tests are one function in all twelve
// regions (101 or 96-97 instructions): it reads the instance descriptor's
// dwords 13 (hit group, & 0x3fff) and 12 (instance id, bits 0-9 and 10-22)
// and the triangle's dword 12 (geometry index from bit 8) from the
// structure, the material record (hit group + geometry) from a buffer, maps
// the hit point into a texture's UV, samples its alpha and accepts at or
// above the record's cutoff (`v_cndmask vD, 3, 0`: 0 accepts, which ends the
// search).
const KNOWN: &[Spec] = &[
    Spec { shader: "559d9f0184e15fe3", header: 0x14a8 },
    Spec { shader: "e8c962358d862e3f", header: 0x0908 },
    Spec { shader: "e8c962358d862e3f", header: 0x16d0 },
    Spec { shader: "e8c962358d862e3f", header: 0x2760 },
    Spec { shader: "e8c962358d862e3f", header: 0x3ad0 },
    Spec { shader: "e8c962358d862e3f", header: 0x4b50 },
    Spec { shader: "afeea48bbb9913ad", header: 0x0978 },
    Spec { shader: "afeea48bbb9913ad", header: 0x1788 },
    Spec { shader: "afeea48bbb9913ad", header: 0x2888 },
    Spec { shader: "a1b20bc47e3c9597", header: 0x0908 },
    Spec { shader: "a1b20bc47e3c9597", header: 0x19a0 },
    Spec { shader: "a1b20bc47e3c9597", header: 0x2d18 },
    Spec { shader: "a1b20bc47e3c9597", header: 0x3db0 },
    Spec { shader: "17829ac71aab4e8d", header: 0x0970 },
    Spec { shader: "17829ac71aab4e8d", header: 0x1a98 },
    // 0873f80dd84a3c5c (DeferredFallbacksAlpha_SkyProbe): three opaque
    // first-hit rays of the per-lane walk (64-bit node pointers, the base in
    // v32, tmin in v7): an accepted hit ends the search with its word in
    // v15 / v14, which the code after tests.
    Spec { shader: "0873f80dd84a3c5c", header: 0x06e0 },
    Spec { shader: "0873f80dd84a3c5c", header: 0x0f30 },
    Spec { shader: "0873f80dd84a3c5c", header: 0x1660 },
    // f22a76fcb967ee59 (ScreenProbes_ResolveGBuffer) and 6d7fe7745ab9c6d8
    // (RaytraceVBuffer…Mixed_WithFar): closest-hit walks with the same
    // candidate test (material flags, alpha in the reflections), committed
    // where it leaves -1; after them the distance, barycentrics, hit kind,
    // the "gave up" flag and the committed hit's fields are read.
    Spec { shader: "f22a76fcb967ee59", header: 0x08b0 },
    Spec { shader: "f22a76fcb967ee59", header: 0x1738 },
    Spec { shader: "f22a76fcb967ee59", header: 0x22e8 },
    Spec { shader: "f22a76fcb967ee59", header: 0x2ff0 },
    Spec { shader: "f22a76fcb967ee59", header: 0x39f8 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x0b88 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x2530 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x3818 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x50c8 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x62a8 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0x79d8 },
    Spec { shader: "6d7fe7745ab9c6d8", header: 0xa338 },
];

/// `VICTORY_RT_NATIVE_TRACE` (local): 1, the known regions are replaced
/// and run where no host structure is found; 2, likewise, and every ray that
/// finds a host structure counts as a hit (a check that the native path
/// runs: its shadows go black); 3, replaced without the console's walk (no
/// read of the console's structures is left: they need not be built);
/// 0 or unset, none.
pub fn native_trace_mode() -> u8 {
    static MODE: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *MODE.get_or_init(|| match std::env::var("VICTORY_RT_NATIVE_TRACE").as_deref().map(str::trim) {
        Ok("1") => 1,
        Ok("2") => 2,
        Ok("3") => 3,
        _ => 0,
    })
}

/// `VICTORY_RT_NATIVE_SKIP=<hash>[@<header>],...` (local, a measurement): these programs, or
/// only these regions of them (header offset in hex), are left out of [`KNOWN`].
fn skipped(spec: &Spec) -> bool {
    static SKIP: std::sync::OnceLock<Vec<(String, Option<usize>)>> = std::sync::OnceLock::new();
    SKIP.get_or_init(|| {
        std::env::var("VICTORY_RT_NATIVE_SKIP")
            .unwrap_or_default()
            .split(',')
            .filter(|x| !x.trim().is_empty())
            .map(|x| {
                let (h, at) = x.trim().split_once('@').map_or((x.trim(), None), |(h, a)| (h, usize::from_str_radix(a.trim_start_matches("0x"), 16).ok()));
                (h.to_ascii_lowercase(), at)
            })
            .collect()
    })
    .iter()
    .any(|(h, at)| spec.shader.starts_with(h.as_str()) && at.is_none_or(|a| a == spec.header))
}

/// Whether the console's walk stays where no host structure is found.
fn console_walk() -> bool {
    native_trace_mode() != 3
}

/// What the translation of the container of hash `shader` (16 digits)
/// depends on beyond the translator's own switches: for the cache key of
/// the programs whose regions [`replaced`] would replace. None for others.
pub fn translation_key(shader: &str) -> Option<Vec<u8>> {
    let shader = shader.to_ascii_lowercase();
    let headers: Vec<String> = KNOWN.iter().filter(|k| k.shader == shader && !skipped(k)).map(|k| format!("{:#x}", k.header)).collect();
    let mode = native_trace_mode();
    (mode != 0 && !headers.is_empty())
        .then(|| format!("native trace {mode} flags {:?} regions {} v13 culling{}", flag_override(), headers.join(","), if no_cull() { " none" } else { "" }).into_bytes())
}

thread_local! {
    /// The hash of the container being translated ([`with_shader`]).
    static SHADER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
    /// What [`replaced`] did, for the caller to log.
    static NOTES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Runs `f` (a translation) as the container of hash `shader` (16 digits):
/// its result and what was done to its traversal regions.
pub fn with_shader<R>(shader: &str, f: impl FnOnce() -> R) -> (R, Vec<String>) {
    SHADER.with(|s| *s.borrow_mut() = Some(shader.to_ascii_lowercase()));
    NOTES.with(|n| n.borrow_mut().clear());
    let r = f();
    SHADER.with(|s| *s.borrow_mut() = None);
    (r, NOTES.with(|n| std::mem::take(&mut *n.borrow_mut())))
}

/// Notes what [`replaced`] did or why it did not.
pub(crate) fn note(line: String) {
    NOTES.with(|n| n.borrow_mut().push(line));
}

/// `p` with the known regions of the container being translated replaced
/// ([`KNOWN`], [`with_shader`]); None when none is.
pub(crate) fn replaced(p: &Program) -> Option<Program> {
    if native_trace_mode() == 0 {
        return None;
    }
    let shader = SHADER.with(|s| s.borrow().clone())?;
    if !KNOWN.iter().any(|k| k.shader == shader && !skipped(k)) {
        return None;
    }
    let names_ours = p.blocks.iter().flat_map(|b| &b.insts).any(|i| {
        i.reads.iter().chain(&i.writes).any(|&(r, _)| matches!(r, Reg::S(c) if c >= OWN_SCENE))
    });
    if names_ours {
        note(format!("native trace: {shader} kept: its code names the native walk's own registers"));
        return None;
    }
    let mut out: Option<Program> = None;
    for (id, spec) in KNOWN.iter().filter(|k| k.shader == shader && !skipped(k)).enumerate() {
        let now = out.as_ref().unwrap_or(p);
        match replace(now, spec, id as u32) {
            Ok((q, how)) => {
                note(format!("native trace: {shader} region {:#x} replaced ({how})", spec.header));
                out = Some(q);
            }
            Err(why) => note(format!("native trace: {shader} region {:#x} kept: {why}", spec.header)),
        }
    }
    out
}

/// No ray culls back faces, whatever the console's walk does: with the culling
/// the console's walks ask for, rays inside rooms passed through the walls and
/// took the sky's light (shops white and grainy). `VICTORY_RT_NATIVE_NO_CULL=0`
/// culls as the console does.
fn no_cull() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VICTORY_RT_NATIVE_NO_CULL").map_or(true, |v| v.trim() != "0"))
}

/// `VICTORY_RT_NATIVE_FLAGS`: the flags of every replaced region's ray
/// instead of its kind's.
fn flag_override() -> Option<u32> {
    std::env::var("VICTORY_RT_NATIVE_FLAGS").ok().and_then(|v| {
        let v = v.trim();
        match v.strip_prefix("0x") {
            Some(h) => u32::from_str_radix(h, 16).ok(),
            None => v.parse().ok(),
        }
    })
}

/// One region replaced (see the module): the program and how.
fn replace(p: &Program, spec: &Spec, id: u32) -> Result<(Program, String), String> {
    if p.wave64 {
        return Err("a wave64 program".into());
    }
    let all = regions(p);
    let r = all.iter().find(|r| r.offset == spec.header).ok_or("no such region")?;
    let regs = registers(p);
    let src = |x: &(Reg, Option<Known>)| -> Result<Src, String> {
        match x.1 {
            Some(Known::Const(c)) => Ok(Src::Const(c)),
            Some(Known::Value(v)) => regs.get(&v).map(|&r| Src::Reg(r)).ok_or_else(|| format!("{:?} has no register", x.0)),
            None => Err(format!("{:?} is not known as the region is entered", x.0)),
        }
    };
    // node pointer (one or two dwords), extent, origin, direction, inverse.
    let at = match r.ray.len() {
        11 => 1,
        12 => 2,
        n => return Err(format!("{n} ray operands")),
    };
    let ray: Vec<Src> = r.ray[at..at + 7].iter().map(src).collect::<Result<_, _>>()?;
    // The structure's address: the descriptor's, or for the 64-bit node
    // pointers of the per-lane walks (whose descriptor has none) the base
    // the pointer is made of (`v_lshlrev_b64 _, 5, v[base]`).
    let base = if at == 2 {
        let (lo, hi) = pointer_base(p, r).ok_or("no base of the node pointer")?;
        [src(&lo)?, src(&hi)?]
    } else {
        let base: Vec<Src> = r.descriptor.get(..2).ok_or("no descriptor")?.iter().map(src).collect::<Result<_, _>>()?;
        [base[0], base[1]]
    };
    // The minimum distance the walk takes hits from (`t < tmin` refused);
    // for the per-lane walks only, so far (the others take 0).
    let tmin = if at == 2 { minimum(p, r, ray[0]).map_or(Ok(Src::Const(0)), |m| src(&m))? } else { Src::Const(0) };
    // The instances the walk takes: its mask test's, else all.
    let mask = instance_mask(p, r)?.map_or(Ok(Src::Const(0xFF)), |m| src(&m))?;
    // Where the region's ways out meet: past blocks that only branch on.
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let only_branches = |b: usize| p.blocks[b].insts.iter().all(|i| matches!(i.name(), "s_branch" | "s_nop"));
    let mut join: Option<usize> = None;
    for &(_, mut t) in &r.exits {
        let mut steps = 0;
        while only_branches(t) && steps < 8 {
            let ir::Exit::Jump(next) = p.blocks[t].exit else { break };
            t = next;
            steps += 1;
        }
        match join {
            None => join = Some(t),
            Some(j) if j == t => {}
            Some(_) => return Err("its ways out do not meet".into()),
        }
    }
    let join = join.ok_or("no way out")?;
    let entries: Vec<usize> = p.blocks[r.header].preds.iter().copied().filter(|q| !body.contains(q)).collect();
    let u = uses(p, &all, r, join, r.ray[at].0)?;
    let how = format!(
        "mask {mask:?}, cull back {}, lanes {:?}, hit words {:?}, distance {:?}, {} committed reads after{}",
        culls_back(p, r),
        u.lanes,
        u.hits,
        u.distance,
        u.after.len(),
        if r.textures { ", candidates tested (textures)" } else if candidate_test(p, r).is_some_and(|t| !t.first) { ", candidates tested (closest)" } else { "" }
    );
    // (the tool's detail: each committed read after it, as answered)
    let how = if std::env::var_os("VICTORY_TRAVERSAL_DETAIL").is_some() {
        let list: Vec<String> = u.after.iter().map(|&((b, k), what)| format!("{:#x} {what:?}", p.blocks[b].insts[k].machine.offset)).collect();
        format!("{how}; after: {}", list.join(", "))
    } else {
        how
    };
    let all_hit = native_trace_mode() == 2;
    let keep = console_walk();
    let test = candidate_test(p, r).filter(|t| r.textures || !t.first);
    let flags = match &test {
        Some(t) if t.first => SHADOW_TESTED,
        Some(_) => CLOSEST_TESTED,
        None => SHADOW,
    };
    // (the console's walks cull back faces where the instance does not
    // say otherwise: `RAY_FLAG_CULL_BACK_FACING_TRIANGLES`, which DXR
    // applies per instance the same way)
    let flags = if culls_back(p, r) && !no_cull() { flags | CULL_BACK } else { flags };
    let query = Query { id, flags: flag_override().unwrap_or(flags) };
    // Without the console's walk: its read of the structure's root before
    // the region (`s_load_dword` of the descriptor's base << 8 | 48), which
    // skips the region for an empty structure, reads "not empty".
    let root = if keep { None } else { Some(root_read(p, r).ok_or("no read of the structure's root before it")?) };
    // The structure reads after the region, answered by the query on its path.
    let mark = |mut blocks: Vec<ir::Block>| -> Vec<ir::Block> {
        for &((b, k), what) in &u.after {
            let i = &mut blocks[b].insts[k];
            i.native = Some(Box::new(Native::Committed { query, what, path: Reg::S(OWN_PATH), scene: Reg::S(OWN_SCENE), keep }));
            i.reads.push((Reg::S(OWN_PATH), Value(u32::MAX)));
            if matches!(what, Cand::Vertex(_)) {
                i.reads.push((Reg::S(OWN_SCENE), Value(u32::MAX)));
            }
        }
        if let Some((b, k)) = root {
            blocks[b].insts[k].native = Some(Box::new(Native::Value(1)));
        }
        blocks
    };
    if let Some(test) = test {
        let marked = Program { blocks: mark(p.blocks.clone()), ..p.clone() };
        let q = with_candidates(&marked, r, &test, &ray, base, mask, join, &entries, &u, query, all_hit, keep)?;
        return Ok((q, how));
    }
    if r.textures {
        return Err("it reads textures without a candidate test".into());
    }
    if u.after.iter().any(|a| matches!(a.1, Cand::Vertex(_))) {
        return Err("it reads the triangle's vertices without a candidate walk".into());
    }
    if u.hits.is_empty() && u.distance.is_none() {
        return Err("nothing after it tests a hit".into());
    }
    let native = NativeTrace {
        flags: query.flags,
        origin: [ray[1], ray[2], ray[3]],
        direction: [ray[4], ray[5], ray[6]],
        extent: ray[0],
        tmin,
        mask,
        base,
        lanes: u.lanes,
        hits: u.hits.clone(),
        path: Reg::S(OWN_PATH),
        distance: u.distance,
        all_hit,
    };
    // The ray query: a vector instruction that reads its operands, EXEC (for
    // its guard), the lane mask and the old values of what it writes, and
    // writes those and SCC ("found"); then the branch on SCC.
    let mut reads: Vec<Reg> = vec![Reg::S(EXEC)];
    for s in native.origin.iter().chain(&native.direction).chain([&native.extent, &native.tmin, &native.mask]).chain(&native.base) {
        if let Src::Reg(r) = *s {
            reads.push(r);
        }
    }
    reads.extend(native.lanes);
    let mut writes: Vec<Reg> = vec![Reg::Scc, Reg::S(OWN_PATH)];
    writes.extend(native.hits.iter().copied());
    writes.extend(native.distance);
    let at = p.blocks[r.header].offset;
    let trace = step(p, at, NOP, reads, writes, Native::Trace(native))?;
    let marked = Program { blocks: mark(p.blocks.clone()), ..p.clone() };
    let q = if keep {
        let branch = machine(p, at, SCC1, "s_cbranch_scc1")?;
        ir::enter_through(&marked, r.header, &entries, vec![trace, branch], join)
    } else {
        ir::enter_instead(&marked, r.header, &entries, vec![trace], join)
    };
    Ok((q.map_err(|e| e.to_string())?, how))
}

/// The base a 64-bit node pointer of region `r`'s first test is made of:
/// the pointer's low dword is `v_add_co_u32` of a node offset and the low
/// dword of `v_lshlrev_b64 _, 5, v[B:B+1]`; B and B+1 as they enter.
fn pointer_base(p: &Program, r: &Region) -> Option<((Reg, Option<Known>), (Reg, Option<Known>))> {
    let defs = defs(p);
    let doms = dominators(p);
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let at = At { p, defs: &defs, body: &body, header: r.header, dom: &doms };
    let def_inst = |v: Value| -> Option<&ir::Inst> {
        match defs.get(&v)? {
            Def::Inst(b, i) => Some(&p.blocks[*b].insts[*i]),
            _ => None,
        }
    };
    let (tb, ti) = r.tests[0];
    let test = &p.blocks[tb].insts[ti];
    let Fields::Image { addr, .. } = &test.fields else { return None };
    let Some(&Operand::Vector { reg: lo, .. }) = addr.first() else { return None };
    let add = def_inst(test.read(Reg::V(lo))?)?;
    let Fields::Valu(v) = &add.fields else { return None };
    if !add.name().starts_with("v_add_co_u32") {
        return None;
    }
    for o in &v.src {
        let Operand::Vector { reg, .. } = *o else { continue };
        let Some(shl) = add.read(Reg::V(reg)).and_then(def_inst) else { continue };
        let Fields::Valu(w) = &shl.fields else { continue };
        if shl.name() != "v_lshlrev_b64" || w.src.first().and_then(constant) != Some(5) {
            continue;
        }
        let Some(&Operand::Vector { reg: b, .. }) = w.src.get(1) else { continue };
        let header = &p.blocks[r.header];
        // (as the ray: the header's phi along the way in where the value
        // at the shift is not known that way)
        let on_entry = |reg: Reg| -> Option<Known> {
            let phi = header.phis.iter().find(|ph| ph.reg == reg)?;
            let mut found = None;
            for (i, q) in header.preds.iter().enumerate() {
                if body.contains(q) {
                    continue;
                }
                let x = entering(phi.args[i], &at, &mut HashSet::new())?;
                match found {
                    None => found = Some(x),
                    Some(y) if y == x => {}
                    Some(_) => return None,
                }
            }
            found
        };
        let known = |n: u16| {
            let reg = Reg::V(n);
            (reg, shl.read(reg).and_then(|x| entering(x, &at, &mut HashSet::new())).or_else(|| on_entry(reg)))
        };
        return Some((known(b), known(b + 1)));
    }
    None
}

/// `RAY_FLAG_CULL_BACK_FACING_TRIANGLES`.
const CULL_BACK: u32 = 0x10;

/// Whether region `r`'s walk culls back faces: its culling mode is the
/// instance's flags byte XOR 1 (`TRIANGLE_CULL_DISABLE` inverted; with
/// `FRONT_COUNTERCLOCKWISE` above it, read signed), as `v_xor_b32 _, flags,
/// c src0_sel:BYTE_3` with `c` moved from 1, or `s_xor_b32 _, flags, 1`
/// followed by `s_bfe_i32 _, _, 0x20000` (its two bits, signed).
fn culls_back(p: &Program, r: &Region) -> bool {
    let defs = defs(p);
    let def_inst = |v: Value| -> Option<&ir::Inst> {
        match defs.get(&v)? {
            Def::Inst(b, i) => Some(&p.blocks[*b].insts[*i]),
            _ => None,
        }
    };
    let mut scalar_xor = false;
    for &b in &r.blocks {
        for i in &p.blocks[b].insts {
            match (i.name(), &i.fields) {
                ("v_xor_b32", Fields::Valu(v)) if v.sdwa.is_some() => {
                    for o in &v.src {
                        if let Operand::Vector { reg, .. } = *o
                            && let Some(m) = i.read(Reg::V(reg)).and_then(def_inst)
                            && m.name() == "v_mov_b32"
                            && matches!(&m.fields, Fields::Valu(w) if w.src.first().and_then(constant) == Some(1))
                        {
                            return true;
                        }
                    }
                }
                ("s_xor_b32", Fields::Sop { src, .. }) if src.get(1).and_then(constant) == Some(1) => scalar_xor = true,
                ("s_bfe_i32", Fields::Sop { src, .. }) if scalar_xor && src.get(1).and_then(constant) == Some(0x20000) => return true,
                _ => {}
            }
        }
    }
    false
}

/// The instance mask region `r`'s walk takes instances by: its test of an
/// instance's dword at +48 (id | mask << 24) as `x & (m << 24)` (then
/// `!= 0`), with m a constant or `s_lshl_b32 _, s, 24` of a register as the
/// region is entered. None if the walk tests none (it takes every instance);
/// an error if its tests disagree.
fn instance_mask(p: &Program, r: &Region) -> Result<Option<(Reg, Option<Known>)>, String> {
    let defs = defs(p);
    let doms = dominators(p);
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let at = At { p, defs: &defs, body: &body, header: r.header, dom: &doms };
    let def_inst = |v: Value| -> Option<&ir::Inst> {
        match defs.get(&v)? {
            Def::Inst(b, i) => Some(&p.blocks[*b].insts[*i]),
            _ => None,
        }
    };
    // An address made with 48: the load's offset, or an or/add of 48 a few
    // steps up it (through moves, lane reads and phis).
    let with_48 = |v: Value| -> bool {
        let mut stack = vec![(v, 0u32)];
        let mut seen: HashSet<Value> = HashSet::new();
        while let Some((v, depth)) = stack.pop() {
            if depth > 6 || !seen.insert(v) {
                continue;
            }
            let i = match defs.get(&v) {
                Some(Def::Phi(b, k)) => {
                    stack.extend(p.blocks[*b].phis[*k].args.iter().map(|&a| (a, depth + 1)));
                    continue;
                }
                Some(Def::Inst(b, k)) => &p.blocks[*b].insts[*k],
                _ => continue,
            };
            let ops: Vec<&Operand> = match &i.fields {
                Fields::Valu(x) => x.src.iter().collect(),
                Fields::Sop { src, .. } => src.iter().collect(),
                _ => continue,
            };
            if matches!(i.name(), "v_or_b32" | "s_or_b32" | "v_add_nc_u32" | "v_add_co_u32" | "s_add_u32" | "s_add_i32")
                && ops.iter().any(|o| constant(o) == Some(48))
            {
                return true;
            }
            for o in ops {
                match *o {
                    Operand::Vector { reg, .. } => stack.extend(i.read(Reg::V(reg)).map(|x| (x, depth + 1))),
                    Operand::Scalar { code, .. } if code < 106 => stack.extend(i.read(Reg::S(code)).map(|x| (x, depth + 1))),
                    _ => {}
                }
            }
        }
        false
    };
    // The operand's value is a load's first dword from an address made with 48.
    let at_48 = |i: &ir::Inst, o: &Operand| -> bool {
        let (v, first) = match *o {
            Operand::Vector { reg, dwords: 1 } => (i.read(Reg::V(reg)), Operand::Vector { reg, dwords: 1 }),
            Operand::Scalar { code, dwords: 1 } if code < 106 => (i.read(Reg::S(code)), Operand::Scalar { code, dwords: 1 }),
            _ => return false,
        };
        let starts = |d: &Option<Operand>| match (d, first) {
            (Some(Operand::Vector { reg, .. }), Operand::Vector { reg: f, .. }) => *reg == f,
            (Some(Operand::Scalar { code, .. }), Operand::Scalar { code: f, .. }) => *code == f,
            _ => false,
        };
        // (through the phis of the walk's blocks: the load is in another block)
        let mut stack: Vec<(Value, u32)> = v.into_iter().map(|v| (v, 0)).collect();
        let mut seen: HashSet<Value> = HashSet::new();
        while let Some((v, depth)) = stack.pop() {
            if depth > 3 || !seen.insert(v) {
                continue;
            }
            let load = match defs.get(&v) {
                Some(Def::Phi(b, k)) => {
                    stack.extend(p.blocks[*b].phis[*k].args.iter().map(|&a| (a, depth + 1)));
                    continue;
                }
                Some(Def::Inst(b, k)) => &p.blocks[*b].insts[*k],
                _ => continue,
            };
            let ok = match &load.fields {
                Fields::Flat { dst, addr: Some(Operand::Vector { reg, .. }), offset, .. } if load.name().starts_with("global_load_dword") => {
                    starts(dst) && (*offset == 48 || load.read(Reg::V(*reg)).is_some_and(with_48))
                }
                Fields::Smem { data, base: Operand::Scalar { code, .. }, offset, .. } if load.name().starts_with("s_load_dword") => {
                    starts(data) && (*offset == 48 || load.read(Reg::S(*code)).is_some_and(with_48))
                }
                _ => false,
            };
            if ok {
                return true;
            }
        }
        false
    };
    let mut found: Vec<(Reg, Option<Known>)> = Vec::new();
    for &b in &r.blocks {
        for i in &p.blocks[b].insts {
            let src: &[Operand] = match (&i.fields, i.name()) {
                (Fields::Valu(v), "v_and_b32") if v.sdwa.is_none() && v.dpp.is_none() => &v.src,
                (Fields::Sop { src, .. }, "s_and_b32") => src,
                _ => continue,
            };
            let [a, c] = src else { continue };
            for (m, x) in [(a, c), (c, a)] {
                if !at_48(i, x) {
                    continue;
                }
                if let Some(k) = constant(m)
                    && k != 0
                    && k & 0xff_ffff == 0
                {
                    found.push((Reg::S(0), Some(Known::Const(k >> 24))));
                } else if let Operand::Scalar { code, dwords: 1 } = *m
                    && let Some(shl) = i.read(Reg::S(code)).and_then(def_inst)
                    && shl.name() == "s_lshl_b32"
                    && let Fields::Sop { src: s2, .. } = &shl.fields
                    && s2.get(1).and_then(constant) == Some(24)
                    && let Some(&Operand::Scalar { code: y, dwords: 1 }) = s2.first()
                {
                    let k = shl.read(Reg::S(y)).and_then(|v| entering(v, &at, &mut HashSet::new()));
                    found.push((Reg::S(y), k));
                }
            }
        }
    }
    let Some(&first) = found.first() else { return Ok(None) };
    if found.iter().any(|f| f.1 != first.1) {
        return Err(format!("instance mask tests that disagree: {found:?}"));
    }
    Ok(Some(first))
}

/// The minimum distance region `r` takes hits from: the other side of a
/// `v_cmp_lt_f32 _, t, m` (t below m refused) whose m enters known and is
/// not the extent.
fn minimum(p: &Program, r: &Region, extent: Src) -> Option<(Reg, Option<Known>)> {
    let defs = defs(p);
    let doms = dominators(p);
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let at = At { p, defs: &defs, body: &body, header: r.header, dom: &doms };
    let regs = registers(p);
    for &b in &r.blocks {
        for i in &p.blocks[b].insts {
            let Fields::Valu(v) = &i.fields else { continue };
            if i.name() != "v_cmp_lt_f32" {
                continue;
            }
            let [Operand::Vector { .. }, Operand::Vector { reg: m, .. }] = v.src[..] else { continue };
            let Some(k) = i.read(Reg::V(m)).and_then(|x| entering(x, &at, &mut HashSet::new())) else { continue };
            let as_src = match k {
                Known::Const(c) => Src::Const(c),
                Known::Value(x) => match regs.get(&x) {
                    Some(&r) => Src::Reg(r),
                    None => continue,
                },
            };
            if as_src != extent {
                return Some((Reg::V(m), Some(k)));
            }
        }
    }
    None
}

/// The read of the structure's root before region `r`: the nearest
/// `s_load_dword` ahead of its header (in a block that dominates it) whose
/// address is `s_or_b32 sA, sA, 48` of `s_lshl_b64 s[A:A+1], _, 8`.
fn root_read(p: &Program, r: &Region) -> Option<(usize, usize)> {
    let doms = dominators(p);
    let defs = defs(p);
    let def_inst = |v: Value| -> Option<&ir::Inst> {
        match defs.get(&v)? {
            Def::Inst(b, i) => Some(&p.blocks[*b].insts[*i]),
            _ => None,
        }
    };
    let mut best: Option<(usize, (usize, usize))> = None;
    let or_48 = |x: Option<&ir::Inst>| {
        x.is_some_and(|o| o.name() == "s_or_b32" && matches!(&o.fields, Fields::Sop { src, .. } if src.get(1).and_then(constant) == Some(48)))
    };
    for &b in doms[r.header].iter().filter(|&&b| b != r.header) {
        for (k, i) in p.blocks[b].insts.iter().enumerate() {
            // (the per-lane walks read it with a vector load of an address
            // moved from `s_or_b32 _, _, 48`)
            if i.name() == "global_load_dword"
                && let Fields::Flat { addr: Some(Operand::Vector { reg, .. }), .. } = &i.fields
                && let Some(mv) = i.read(Reg::V(*reg)).and_then(def_inst)
                && mv.name() == "v_mov_b32"
                && let Fields::Valu(v) = &mv.fields
                && let Some(&Operand::Scalar { code, .. }) = v.src.first()
                && or_48(mv.read(Reg::S(code)).and_then(def_inst))
            {
                let at = i.machine.offset;
                if at < r.offset && best.is_none_or(|(o, _)| at > o) {
                    best = Some((at, (b, k)));
                }
                continue;
            }
            let Fields::Smem { base: Operand::Scalar { code, .. }, offset: 0, .. } = &i.fields else { continue };
            if i.name() != "s_load_dword" {
                continue;
            }
            let Some(or) = i.read(Reg::S(*code)).and_then(def_inst) else { continue };
            let Fields::Sop { src, .. } = &or.fields else { continue };
            if or.name() != "s_or_b32" || src.get(1).and_then(constant) != Some(48) {
                continue;
            }
            let Some(Operand::Scalar { code: a, .. }) = src.first() else { continue };
            let Some(shl) = or.read(Reg::S(*a)).and_then(def_inst) else { continue };
            let shifted = shl.name() == "s_lshl_b64" && matches!(&shl.fields, Fields::Sop { src, .. } if src.get(1).and_then(constant) == Some(8));
            let at = i.machine.offset;
            if shifted && at < r.offset && best.is_none_or(|(o, _)| at > o) {
                best = Some((at, (b, k)));
            }
        }
    }
    best.map(|b| b.1)
}

/// What the code after a region reads of it: the lanes that walk (the
/// header's `v_and_b32 vX, sL, vY` with vY = 1 << lane), the hit words (what
/// the code after tests `!= 0` of what the region leaves: the hit's word and
/// node pointers, set to 1 on a hit), the distance (the join reads the extent
/// register as the region leaves it) and the reads of the structure for the
/// committed hit after it (addresses made from the hit words).
struct Uses {
    lanes: Option<Reg>,
    hits: Vec<Reg>,
    distance: Option<Reg>,
    after: Vec<((usize, usize), Cand)>,
    /// What the code after reads as an operand (not the old value a
    /// lane-masked write keeps) of what the region leaves, first reads only.
    reads: Vec<(Reg, Value)>,
}

fn uses(p: &Program, all: &[Region], r: &Region, join: usize, extent: Reg) -> Result<Uses, String> {
    let header = &p.blocks[r.header];
    let mut lanes = None;
    for inst in &header.insts {
        let Fields::Valu(v) = &inst.fields else { continue };
        if inst.name() != "v_and_b32" {
            continue;
        }
        let [Operand::Scalar { code, .. }, Operand::Vector { reg, .. }] = v.src[..] else { continue };
        let y = inst.read(Reg::V(reg));
        let shifted = header.insts.iter().any(|i| {
            i.name() == "v_lshlrev_b32"
                && y.is_some()
                && i.write(Reg::V(reg)) == y
                && matches!(&i.fields, Fields::Valu(w) if w.src.get(1) == Some(&Operand::Const(129)))
        });
        if shifted {
            lanes = Some(Reg::S(code));
            break;
        }
    }
    let j = &p.blocks[join];
    // The code after it: blocks the join dominates, outside every region.
    let doms = dominators(p);
    let in_regions: HashSet<usize> = all.iter().flat_map(|r| r.blocks.iter().copied()).collect();
    let after: Vec<usize> = (0..p.blocks.len()).filter(|&b| doms[b].contains(&join) && !in_regions.contains(&b)).collect();
    // What the region leaves: the join's phis, and (one way out, no phi)
    // the values it defines itself.
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let mut left: HashMap<Value, Reg> = j.phis.iter().map(|ph| (ph.value, ph.reg)).collect();
    for &b in &r.blocks {
        for i in &p.blocks[b].insts {
            for &(reg, v) in &i.writes {
                left.insert(v, reg);
            }
        }
        for ph in &p.blocks[b].phis {
            left.insert(ph.value, ph.reg);
        }
    }
    let _ = &body;
    let mut hits: Vec<Reg> = Vec::new();
    for &b in &after {
        for i in &p.blocks[b].insts {
            let Fields::Valu(v) = &i.fields else { continue };
            // (`!= 0`, `== 0`, or its bit 2 alone: `& 4`)
            let tests = match i.name() {
                "v_cmp_ne_u32" | "v_cmpx_ne_u32" | "v_cmp_eq_u32" | "v_cmpx_eq_u32" => Operand::Const(128),
                "v_and_b32" => Operand::Const(132),
                _ => continue,
            };
            if let [c, Operand::Vector { reg, .. }] = v.src[..]
                && c == tests
                && let Some(x) = i.read(Reg::V(reg))
                && left.get(&x) == Some(&Reg::V(reg))
                && !hits.contains(&Reg::V(reg))
            {
                hits.push(Reg::V(reg));
            }
        }
    }
    hits.sort();
    let distance = j.phis.iter().find(|ph| ph.reg == extent).and_then(|ph| {
        j.insts.iter().any(|i| i.reads.contains(&(extent, ph.value))).then_some(extent)
    });
    // The structure reads for the committed hit: an address made from what
    // the region left in a hit word.
    let defs = defs(p);
    let def_inst = |v: Value| -> Option<(&ir::Inst, usize, usize)> {
        match defs.get(&v)? {
            Def::Inst(b, i) => Some((&p.blocks[*b].insts[*i], *b, *i)),
            _ => None,
        }
    };
    // From a hit word, by its arithmetic; whether a load lies on the way.
    fn from_hit<'a>(
        v: Value,
        depth: u32,
        left: &HashMap<Value, Reg>,
        hits: &[Reg],
        def: &dyn Fn(Value) -> Option<(&'a ir::Inst, usize, usize)>,
        loaded: &mut bool,
    ) -> bool {
        if left.get(&v).is_some_and(|r| hits.contains(r)) {
            return true;
        }
        if depth == 0 {
            return false;
        }
        let Some((i, _, _)) = def(v) else { return false };
        if i.name().starts_with("global_load") {
            *loaded = true;
        }
        i.reads.iter().filter(|(r, _)| !matches!(r, Reg::S(EXEC) | Reg::Scc)).any(|&(_, x)| from_hit(x, depth - 1, left, hits, def, loaded))
    }
    let mut reads_after = Vec::new();
    for &b in &after {
        for (k, i) in p.blocks[b].insts.iter().enumerate() {
            if !i.name().starts_with("global_load") {
                continue;
            }
            let Fields::Flat { addr: Some(Operand::Vector { reg, .. }), .. } = &i.fields else { continue };
            let Some(a) = i.read(Reg::V(*reg)) else { continue };
            let mut loaded = false;
            if !from_hit(a, 10, &left, &hits, &def_inst, &mut loaded) {
                continue;
            }
            // (a read of the program's own constants, `s_getpc_b64` plus an
            // offset the hit picks: no read of the structure)
            if of_code(p, &defs, a) {
                continue;
            }
            reads_after.push(((b, k), field_of(p, &defs, i)?));
        }
    }
    let mut vertices: Vec<usize> = (0..reads_after.len()).filter(|&n| matches!(reads_after[n].1, Cand::Vertex(_))).collect();
    vertices.sort_by_key(|&n| {
        let ((b, k), _) = reads_after[n];
        p.blocks[b].insts[k].machine.offset
    });
    if !matches!(vertices.len(), 0 | 3) {
        return Err(format!("{} vertex reads after it", vertices.len()));
    }
    for (k, &n) in vertices.iter().enumerate() {
        reads_after[n].1 = Cand::Vertex(k as u8);
    }
    let mut reads: Vec<(Reg, Value)> = Vec::new();
    let mut ordered = after.clone();
    ordered.sort_by_key(|&b| p.blocks[b].offset);
    for b in ordered {
        for i in &p.blocks[b].insts {
            for reg in operands(i) {
                if let Some(x) = i.read(reg)
                    && left.contains_key(&x)
                    && !reads.iter().any(|r| r.0 == reg)
                {
                    reads.push((reg, x));
                }
            }
        }
    }
    Ok(Uses { lanes, hits, distance, after: reads_after, reads })
}

/// Whether address `v` is made from `s_getpc_b64` (the program's own code).
fn of_code(p: &Program, defs: &HashMap<Value, Def>, v: Value) -> bool {
    let mut stack = vec![(v, 0u32)];
    let mut seen: HashSet<Value> = HashSet::new();
    while let Some((v, depth)) = stack.pop() {
        if depth > 6 || !seen.insert(v) {
            continue;
        }
        let Some(Def::Inst(b, k)) = defs.get(&v) else { continue };
        let i = &p.blocks[*b].insts[*k];
        if i.name() == "s_getpc_b64" {
            return true;
        }
        if i.name().starts_with("global_load") {
            continue;
        }
        stack.extend(i.reads.iter().filter(|(r, _)| !matches!(r, Reg::S(EXEC) | Reg::Scc)).map(|&(_, x)| (x, depth + 1)));
    }
    false
}

/// The registers instruction `i` reads as operands (sources, addresses, data).
fn operands(i: &ir::Inst) -> Vec<Reg> {
    let mut v = Vec::new();
    let mut op = |o: &Operand| match *o {
        Operand::Vector { reg, dwords } => (0..dwords).for_each(|k| v.push(Reg::V(reg + u16::from(k)))),
        Operand::Scalar { code, dwords } => (0..dwords).for_each(|k| v.push(Reg::S(code + k))),
        _ => {}
    };
    match &i.fields {
        Fields::Valu(x) => x.src.iter().for_each(&mut op),
        Fields::Sop { src, .. } => src.iter().for_each(&mut op),
        Fields::Flat { addr, data, .. } => addr.iter().chain(data.iter()).for_each(&mut op),
        Fields::Ds { addr, data, .. } => addr.iter().chain(data.iter()).for_each(&mut op),
        Fields::Buffer { addr, data, .. } => std::iter::once(addr).chain(data.iter()).for_each(&mut op),
        Fields::Image { addr, .. } => addr.iter().for_each(&mut op),
        _ => {}
    }
    v
}

/// What a read of the console's structure takes, by the constants its
/// address is made with and whether a load lies on the way: an instance's
/// dword at +48 (id), +52 (hit group), +60 (its bottom level's base: any
/// value, what is read through it is answered too), +0x70 (its place); a
/// triangle's (under a base loaded from its instance) +48 (geometry and
/// flags) and +52/+56 (primitive).
fn field_of(p: &Program, defs: &HashMap<Value, Def>, load: &ir::Inst) -> Result<Cand, String> {
    let Fields::Flat { addr: Some(Operand::Vector { reg, .. }), .. } = &load.fields else {
        return Err(format!("a load at {:#x} without an address register", load.machine.offset));
    };
    let start = load.read(Reg::V(*reg)).ok_or("a load address without a value")?;
    let mut consts: Vec<u32> = Vec::new();
    let mut loaded = false;
    // (a vertex's address: 12 bytes times its place in the node)
    let mut twelve = false;
    let mut seen: HashSet<Value> = HashSet::new();
    let mut stack = vec![(start, 0u32)];
    while let Some((v, depth)) = stack.pop() {
        if depth > 8 || !seen.insert(v) {
            continue;
        }
        let i = match defs.get(&v) {
            Some(Def::Inst(b, k)) => &p.blocks[*b].insts[*k],
            Some(Def::Phi(b, k)) => {
                stack.extend(p.blocks[*b].phis[*k].args.iter().map(|&a| (a, depth + 1)));
                continue;
            }
            _ => continue,
        };
        let name = i.name();
        if name.starts_with("global_load") {
            loaded |= depth <= 5;
            continue;
        }
        let ops: Vec<&Operand> = match &i.fields {
            Fields::Valu(x) => x.src.iter().collect(),
            Fields::Sop { src, .. } => src.iter().collect(),
            _ => Vec::new(),
        };
        if name == "v_mul_u32_u24" && ops.iter().any(|o| constant(o) == Some(12)) {
            twelve = true;
        }
        let adds = matches!(
            name,
            "v_or_b32" | "s_or_b32" | "v_add_nc_u32" | "v_add_co_u32" | "s_add_u32" | "v_cndmask_b32" | "v_lshl_add_u32" | "v_lshl_or_b32"
        );
        for (n, o) in ops.iter().enumerate() {
            if adds && !(name.starts_with("v_lshl_") && n < 2)
                && let Some(c) = constant(o)
            {
                consts.push(c);
            }
            match **o {
                Operand::Vector { reg, dwords } => (0..dwords).filter_map(|k| i.read(Reg::V(reg + u16::from(k)))).for_each(|x| stack.push((x, depth + 1))),
                Operand::Scalar { code, dwords } if code < 106 => {
                    (0..dwords).filter_map(|k| i.read(Reg::S(code + k))).for_each(|x| stack.push((x, depth + 1)))
                }
                _ => {}
            }
        }
    }
    let has = |c: u32| consts.contains(&c);
    // A triangle's vertex (three floats, under a base loaded from its
    // instance), or a row of the instance's own transform (+0, +16, +32).
    if load.name() == "global_load_dwordx3" && loaded && twelve {
        return Ok(Cand::Vertex(0));
    }
    if load.name() == "global_load_dwordx4" && consts.iter().all(|&c| c == 16 || c == 32) {
        return Ok(Cand::ObjectToWorld(consts.first().map_or(0, |&c| (c / 16) as u8)));
    }
    Ok(if has(0x70) {
        Cand::InstanceIndex
    } else if loaded && (has(52) || has(56)) {
        Cand::PrimitiveIndex
    } else if loaded && has(48) {
        Cand::GeometryIndex(8)
    } else if has(52) {
        Cand::HitGroup
    } else if has(60) {
        Cand::Const(0)
    } else if has(48) {
        Cand::InstanceId
    } else {
        return Err(format!("a read of the structure at {:#x} of no known field ({consts:?})", load.machine.offset));
    })
}

/// A region's see-through candidate test (see [`with_candidates`]): its first
/// block, the block it ends at, its blocks, what it decides with and when it
/// commits, and whether a commit ends the walk.
struct Test {
    start: usize,
    end: usize,
    sub: Vec<usize>,
    accept: Reg,
    when: u32,
    first: bool,
}

/// Region `r`'s candidate test, if it has one: its first block begins with
/// `v_bfe_u32 _, flags, 4, 2` (the instance's opacity bits); it ends at the
/// nearest block every way from there passes; it decides with
/// `v_cndmask_b32 vD, 3, 0, vcc` (0 commits and ends the walk) or with
/// `v_cmp_eq_u32 vcc, -1, vA` ahead of the commit's selects (-1 commits).
fn candidate_test(p: &Program, r: &Region) -> Option<Test> {
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let first_real = |b: usize| p.blocks[b].insts.iter().find(|i| i.name() != "s_nop");
    let is_start = |i: &ir::Inst| {
        i.name() == "v_bfe_u32"
            && matches!(&i.fields, Fields::Valu(v) if v.src.get(1) == Some(&Operand::Const(132)) && v.src.get(2) == Some(&Operand::Const(130)))
    };
    let starts: Vec<usize> = r.blocks.iter().copied().filter(|&b| first_real(b).is_some_and(is_start)).collect();
    let [start] = starts[..] else { return None };
    let reach_without = |skip: usize| -> HashSet<usize> {
        let mut seen = HashSet::new();
        let mut stack = vec![start];
        while let Some(x) = stack.pop() {
            if x == skip || x == r.header || !body.contains(&x) || !seen.insert(x) {
                continue;
            }
            stack.extend(p.blocks[x].exit.successors());
        }
        seen
    };
    let leaves = |x: usize| {
        let next = p.blocks[x].exit.successors();
        next.is_empty() || next.iter().any(|s| *s == r.header || !body.contains(s))
    };
    let end = reach_without(usize::MAX)
        .into_iter()
        .filter(|&e| e != start)
        .filter_map(|e| {
            let w = reach_without(e);
            (!w.iter().any(|&x| leaves(x))).then_some((w.len(), e))
        })
        .min()
        .map(|x| x.1)?;
    let mut sub: Vec<usize> = reach_without(end).into_iter().collect();
    sub.sort_unstable();
    let insts: Vec<&ir::Inst> = sub.iter().flat_map(|&b| &p.blocks[b].insts).collect();
    let ends = insts.iter().find_map(|i| match &i.fields {
        Fields::Valu(v) if i.name() == "v_cndmask_b32" && v.src.first() == Some(&Operand::Const(131)) && v.src.get(1) == Some(&Operand::Const(128)) => {
            match v.dst {
                Some(Operand::Vector { reg, .. }) => Some(Reg::V(reg)),
                _ => None,
            }
        }
        _ => None,
    });
    if let Some(accept) = ends {
        return Some(Test { start, end, sub, accept, when: 0, first: true });
    }
    // The last `v_cmp_eq_u32 vcc, -1, vA` of the test, ahead of its selects.
    let commits = insts.iter().rev().find_map(|i| match &i.fields {
        Fields::Valu(v) if i.name() == "v_cmp_eq_u32" => match v.src[..] {
            [Operand::Const(193), Operand::Vector { reg, .. }] => Some(Reg::V(reg)),
            _ => None,
        },
        _ => None,
    })?;
    Some(Test { start, end, sub, accept: commits, when: u32::MAX, first: false })
}

/// What the commit of region `r` left in value `v`, read after it: traced
/// back through phis, moves and selects to the node test's results (t at
/// dword 0 over 1, the barycentrics at 2 and 3 over 1), the hit kind's
/// constants or the "gave up" flag's select.
fn out_of(p: &Program, defs: &HashMap<Value, Def>, results: &[Value], v: Value, depth: u32) -> Option<Out> {
    if depth > 12 {
        return None;
    }
    let i = match defs.get(&v)? {
        Def::Phi(b, k) => return p.blocks[*b].phis[*k].args.iter().find_map(|&a| out_of(p, defs, results, a, depth + 1)),
        Def::Inst(b, k) => &p.blocks[*b].insts[*k],
        Def::Input => return None,
    };
    let Fields::Valu(f) = &i.fields else { return None };
    let src_value = |o: &Operand| match *o {
        Operand::Vector { reg, .. } => i.read(Reg::V(reg)),
        _ => None,
    };
    match i.name() {
        "v_mov_b32" => out_of(p, defs, results, src_value(f.src.first()?)?, depth + 1),
        "v_cndmask_b32" => {
            if f.src.first() == Some(&Operand::Const(128)) && f.src.get(1) == Some(&Operand::Const(193)) {
                return Some(Out::Zero);
            }
            if f.src.iter().any(|o| matches!(o, Operand::Literal(0xfe) | Operand::Literal(0xff))) {
                return Some(Out::HitKind);
            }
            f.src.iter().take(2).filter_map(src_value).find_map(|x| out_of(p, defs, results, x, depth + 1))
        }
        "v_xor_b32" => f.src.iter().filter_map(src_value).find_map(|x| out_of(p, defs, results, x, depth + 1)).filter(|o| *o == Out::HitKind),
        "v_mul_legacy_f32" | "v_mul_f32" => f.src.iter().filter_map(src_value).find_map(|x| match results.iter().position(|r| *r == x) {
            Some(0) => Some(Out::RayT),
            Some(2) => Some(Out::BaryU),
            Some(3) => Some(Out::BaryV),
            _ => None,
        }),
        _ => None,
    }
}

/// `v_nop`, `s_cbranch_scc0`, `s_cbranch_scc1`, `s_and_b32 exec_lo, exec_lo,
/// vcc_lo`, `v_cmp_ne_u32 vcc_lo, 0, v0`, `s_mov_b32 s100, s101`.
const NOP: u32 = 0x7E00_0000;
const SCC0: u32 = 0xBF84_0000;
const SCC1: u32 = 0xBF85_0000;
const AND_EXEC_VCC: u32 = 0x877E_6A7E;
const CMP: u32 = 0x7D8A_0080;
const MOV: u32 = 0xBE80_0300 | (100 << 16) | 101;
const VCC: u8 = ir::VCC;

/// The console instruction `word` (its name checked) as if at `at`.
fn machine(p: &Program, at: usize, word: u32, name: &str) -> Result<ir::Inst, String> {
    let i = ir::single(word, at, p.wave64, p.vgprs).map_err(|e| e.to_string())?;
    if i.name() != name {
        return Err(format!("{word:#x} is {} rather than {name}", i.name()));
    }
    Ok(i)
}

/// A native step on the instruction `word` (`NOP` or `CMP`): it reads EXEC
/// (for its guard), `reads` and the old value of every VGPR it writes.
fn step(p: &Program, at: usize, word: u32, reads: Vec<Reg>, writes: Vec<Reg>, native: Native) -> Result<ir::Inst, String> {
    let mut i = machine(p, at, word, if word == CMP { "v_cmp_ne_u32" } else { "v_nop" })?;
    let mut r: Vec<Reg> = i.reads.iter().map(|x| x.0).collect();
    r.push(Reg::S(EXEC));
    r.extend(reads);
    r.extend(writes.iter().filter(|w| matches!(w, Reg::V(_))));
    let mut w: Vec<Reg> = i.writes.iter().map(|x| x.0).collect();
    w.extend(writes);
    r.sort();
    r.dedup();
    w.sort();
    w.dedup();
    i.reads = r.into_iter().map(|r| (r, Value(u32::MAX))).collect();
    i.writes = w.into_iter().map(|r| (r, Value(u32::MAX))).collect();
    i.native = Some(Box::new(native));
    Ok(i)
}

/// `s_mov_b32` from scalar `from` to `to`, any codes.
fn mov(p: &Program, at: usize, to: u8, from: u8) -> Result<ir::Inst, String> {
    let mut i = machine(p, at, MOV, "s_mov_b32")?;
    if let Fields::Sop { dst: Some(Operand::Scalar { code, .. }), src, .. } = &mut i.fields {
        *code = to;
        if let Some(Operand::Scalar { code, .. }) = src.first_mut() {
            *code = from;
        }
    }
    i.reads = vec![(Reg::S(from), Value(u32::MAX))];
    i.writes = vec![(Reg::S(to), Value(u32::MAX))];
    Ok(i)
}

/// A region that tests see-through candidates replaced (see the module):
///
/// ```text
/// find:   the host structure for the descriptor (SCC) -> begin, or the region
/// begin:  save EXEC; TraceRayInline in the lanes that trace (VCC); EXEC &= them -> walk, or end
/// walk:   Proceed() (VCC); EXEC &= it -> candidate, or end
/// candidate: save EXEC; the candidate's values into the test's registers -> the test (a copy)
/// commit: EXEC back; committed where the test accepted -> walk
/// end:    EXEC back; the hit word and distance -> after the region
/// ```
#[allow(clippy::too_many_arguments)]
fn with_candidates(
    p: &Program,
    r: &Region,
    test: &Test,
    ray: &[Src],
    base: [Src; 2],
    mask: Src,
    join: usize,
    entries: &[usize],
    u: &Uses,
    query: Query,
    all_hit: bool,
    keep: bool,
) -> Result<Program, String> {
    let body: HashSet<usize> = r.blocks.iter().copied().collect();
    let defs = defs(p);
    let regs = registers(p);
    let doms = dominators(p);
    let first_real = |b: usize| p.blocks[b].insts.iter().find(|i| i.name() != "s_nop");
    let (start, end, accept, when) = (test.start, test.end, test.accept, test.when);
    let sub: &[usize] = &test.sub;
    let Some(Fields::Valu(v)) = first_real(start).map(|i| &i.fields) else { return Err("no test".into()) };
    let flags_reg = match v.src.first().copied() {
        Some(Operand::Vector { reg, .. }) => Reg::V(reg),
        Some(Operand::Scalar { code, .. }) => Reg::S(code),
        _ => return Err("no instance flags".into()),
    };
    let subset: HashSet<usize> = sub.iter().copied().collect();
    // What it reads of the walk around it.
    let from_walk = |v: &Value| matches!(defs.get(v), Some(Def::Phi(b, _)) | Some(Def::Inst(b, _)) if body.contains(b) && !subset.contains(b));
    let mut inputs: Vec<Reg> = Vec::new();
    for &b in sub {
        for i in &p.blocks[b].insts {
            for &(reg, v) in &i.reads {
                if from_walk(&v) && !inputs.contains(&reg) {
                    inputs.push(reg);
                }
            }
        }
    }
    let mut values: Vec<(Reg, Cand)> = vec![(flags_reg, Cand::Const(0))];
    let mut tmin = Src::Const(0);
    let insts_in = |blocks: &[usize]| -> Vec<&ir::Inst> { blocks.iter().flat_map(|&b| &p.blocks[b].insts).collect() };
    for i in insts_in(sub) {
        let Fields::Valu(v) = &i.fields else {
            if let (Fields::Sop { src, .. }, "s_cmp_lg_u32") = (&i.fields, i.name())
                && let [Operand::Scalar { code, .. }, Operand::Const(128)] = src[..]
                && inputs.contains(&Reg::S(code))
            {
                values.push((Reg::S(code), Cand::Const(1)));
            }
            continue;
        };
        match (i.name(), &v.src[..]) {
            // The triangle's flags and geometry (dword 12): its geometry, opaque bit clear.
            ("v_and_or_b32", [Operand::Vector { reg, .. }, Operand::Const(129), _]) if inputs.contains(&Reg::V(*reg)) => {
                values.push((Reg::V(*reg), Cand::GeometryIndex(8)))
            }
            // The triangle's node pointer: any but none.
            ("v_cmp_ne_u32", [Operand::Const(128), Operand::Vector { reg, .. }]) if inputs.contains(&Reg::V(*reg)) => {
                values.push((Reg::V(*reg), Cand::Const(1)))
            }
            _ => {}
        }
    }
    // The distance: what the walk compares with its minimum before the test.
    let walk: Vec<usize> = r.blocks.iter().copied().filter(|b| !subset.contains(b)).collect();
    let at_region = At { p, defs: &defs, body: &body, header: r.header, dom: &doms };
    for i in insts_in(&walk) {
        let Fields::Valu(v) = &i.fields else { continue };
        if i.name() == "v_cmp_ge_f32"
            && let [Operand::Vector { reg: t, .. }, Operand::Vector { reg: min, .. }] = v.src[..]
            && inputs.contains(&Reg::V(t))
        {
            values.push((Reg::V(t), Cand::RayT));
            // (one side may be the extent, `t >= extent` refused: not a minimum)
            let m = match i.read(Reg::V(min)).and_then(|m| entering(m, &at_region, &mut HashSet::new())) {
                Some(Known::Value(m)) => regs.get(&m).map(|&r| Src::Reg(r)),
                Some(Known::Const(c)) => Some(Src::Const(c)),
                None => None,
            };
            if let Some(m) = m
                && m != ray[0]
            {
                tmin = m;
            }
        }
    }
    // The node test's results the test reads (distance numerator,
    // denominator, the two barycentric numerators) and the denominator's
    // reciprocal: per candidate, as the query has them (with the side the
    // candidate was hit from as their sign; the walk's flags, answered 0
    // above, then add nothing to it).
    let mut results: HashMap<Value, u8> = HashMap::new();
    for i in insts_in(&walk) {
        if i.name().starts_with("image_bvh")
            && let Fields::Image { data: Operand::Vector { reg: d, .. }, .. } = &i.fields
        {
            for k in 0..4u8 {
                if let Some(v) = i.write(Reg::V(*d + u16::from(k))) {
                    results.insert(v, k);
                }
            }
        }
    }
    let mut reciprocals: HashSet<Value> = HashSet::new();
    for i in insts_in(&walk) {
        if i.name() == "v_rcp_f32"
            && let Fields::Valu(v) = &i.fields
            && let [Operand::Vector { reg, .. }] = v.src[..]
            && i.read(Reg::V(reg)).is_some_and(|x| results.get(&x) == Some(&1))
            && let Some(Operand::Vector { reg: dst, .. }) = v.dst
            && let Some(w) = i.write(Reg::V(dst))
        {
            reciprocals.insert(w);
        }
    }
    for &reg in &inputs {
        if !matches!(reg, Reg::V(_)) || values.iter().any(|v| v.0 == reg) {
            continue;
        }
        let (mut found, mut other): (Option<Cand>, bool) = (None, false);
        let mut seen: HashSet<Value> = HashSet::new();
        let mut stack: Vec<(Value, u32)> = Vec::new();
        for i in insts_in(sub) {
            if let Some(v) = i.read(reg)
                && from_walk(&v)
            {
                stack.push((v, 0));
            }
        }
        while let Some((x, d)) = stack.pop() {
            if d > 4 || !seen.insert(x) {
                continue;
            }
            match defs.get(&x) {
                Some(Def::Phi(b, k)) if body.contains(b) => stack.extend(p.blocks[*b].phis[*k].args.iter().map(|&a| (a, d + 1))),
                _ => {
                    // (values from before the walk say nothing)
                    let c = match results.get(&x) {
                        Some(&k) => Some([Cand::TNum, Cand::Facing, Cand::Bary(0), Cand::Bary(1)][usize::from(k)]),
                        None if reciprocals.contains(&x) => Some(Cand::Facing),
                        None => None,
                    };
                    match c {
                        Some(c) if found.is_none_or(|f| f == c) => found = Some(c),
                        Some(_) => other = true,
                        None => {}
                    }
                }
            }
        }
        if let (Some(c), false) = (found, other) {
            values.push((reg, c));
        }
    }
    values.sort_by_key(|x| x.0);
    values.dedup_by_key(|x| x.0);
    let unknown: Vec<Reg> = inputs
        .iter()
        .copied()
        .filter(|r| !values.iter().any(|v| v.0 == *r))
        .filter(|r| !matches!(r, Reg::S(EXEC) | Reg::S(VCC) | Reg::Scc))
        .collect();
    if !values.iter().any(|v| v.1 == Cand::RayT) {
        return Err("no candidate distance".into());
    }
    // The test's reads of the structure: by the address's last step.
    let mut loads: HashMap<(usize, usize), Cand> = HashMap::new();
    for &b in sub {
        for (k, i) in p.blocks[b].insts.iter().enumerate() {
            if !i.name().starts_with("global_load") {
                continue;
            }
            loads.insert((b, k), field_of(p, &defs, i)?);
        }
    }
    // The blocks.
    let n = p.blocks.len();
    let (find, begin, walk_b, cand_b, commit_b, end_b) = (n, n + 1, n + 2, n + 3, n + 4, n + 5);
    let clone_of: HashMap<usize, usize> = sub.iter().enumerate().map(|(j, &b)| (b, n + 6 + j)).collect();
    let at = p.blocks[r.header].offset;
    let src_regs = |list: &[Src]| -> Vec<Reg> {
        list.iter()
            .filter_map(|s| match *s {
                Src::Reg(r) => Some(r),
                Src::Const(_) => None,
            })
            .collect()
    };
    let block = |insts: Vec<ir::Inst>, exit: ir::Exit| ir::Block { offset: at, preds: Vec::new(), phis: Vec::new(), insts, exit };
    let mut new = Vec::new();
    let found = step(
        p,
        at,
        NOP,
        src_regs(&base),
        vec![Reg::Scc, Reg::S(OWN_SCENE), Reg::S(OWN_PATH)],
        Native::Find { base, scene: Reg::S(OWN_SCENE), path: Reg::S(OWN_PATH) },
    )?;
    if keep {
        new.push(block(vec![found, machine(p, at, SCC1, "s_cbranch_scc1")?], ir::Exit::Branch { taken: begin, not_taken: r.header }));
    } else {
        new.push(block(vec![found], ir::Exit::Jump(begin)));
    }
    let mut begin_reads = src_regs(ray);
    begin_reads.extend(src_regs(&[tmin, mask]));
    begin_reads.push(Reg::S(OWN_SCENE));
    begin_reads.push(Reg::S(OWN_PATH));
    begin_reads.extend(u.lanes);
    let begun = Native::Begin {
        query,
        origin: [ray[1], ray[2], ray[3]],
        direction: [ray[4], ray[5], ray[6]],
        tmin,
        extent: ray[0],
        mask,
        scene: Reg::S(OWN_SCENE),
        path: Reg::S(OWN_PATH),
        lanes: u.lanes,
    };
    new.push(block(
        vec![
            mov(p, at, OWN_SAVED, EXEC)?,
            step(p, at, CMP, begin_reads, Vec::new(), begun)?,
            mov(p, at, OWN_TRACED, VCC)?,
            machine(p, at, AND_EXEC_VCC, "s_and_b32")?,
            machine(p, at, SCC0, "s_cbranch_scc0")?,
        ],
        ir::Exit::Branch { taken: end_b, not_taken: walk_b },
    ));
    new.push(block(
        vec![
            step(p, at, CMP, Vec::new(), Vec::new(), Native::Proceed { query })?,
            machine(p, at, AND_EXEC_VCC, "s_and_b32")?,
            machine(p, at, SCC0, "s_cbranch_scc0")?,
        ],
        ir::Exit::Branch { taken: end_b, not_taken: cand_b },
    ));
    let cand_writes: Vec<Reg> = values.iter().map(|v| v.0).collect();
    new.push(block(
        vec![
            mov(p, at, OWN_CANDIDATES, EXEC)?,
            step(p, at, NOP, Vec::new(), cand_writes, Native::Candidate { query, values: values.clone() })?,
        ],
        ir::Exit::Jump(clone_of[&start]),
    ));
    new.push(block(
        vec![
            mov(p, at, EXEC, OWN_CANDIDATES)?,
            step(p, at, NOP, vec![accept], Vec::new(), Native::Commit { query, accept, when })?,
        ],
        ir::Exit::Jump(walk_b),
    ));
    // What else the code after reads of the walk's committed hit: by what the
    // commit put there (what the test itself writes comes out of its copy).
    let written_in_test: HashSet<Reg> = sub.iter().flat_map(|&b| &p.blocks[b].insts).flat_map(|i| i.writes.iter().map(|w| w.0)).collect();
    let (tb, ti) = r.tests[0];
    let results: Vec<Value> = p.blocks[tb].insts[ti].writes.iter().filter(|w| matches!(w.0, Reg::V(_))).map(|w| w.1).collect();
    let mut extra: Vec<(Reg, Out)> = Vec::new();
    let mut unread: Vec<Reg> = Vec::new();
    for &(reg, v) in &u.reads {
        if u.hits.contains(&reg) || u.distance == Some(reg) || written_in_test.contains(&reg) || !matches!(reg, Reg::V(_)) {
            continue;
        }
        match out_of(p, &defs, &results, v, 0) {
            Some(o) => extra.push((reg, o)),
            None => unread.push(reg),
        }
    }
    if !unread.is_empty() {
        return Err(format!("what the code after reads of {unread:?} is not known (outputs found: {extra:?})"));
    }
    if u.hits.is_empty() && u.distance.is_none() && extra.is_empty() {
        return Err("nothing after it reads what it found".into());
    }
    note(format!("native trace: region {:#x} gives back {extra:?} besides hit words {:?} and distance {:?}", r.offset, u.hits, u.distance));
    let mut end_writes: Vec<Reg> = u.hits.clone();
    end_writes.extend(u.distance);
    end_writes.extend(extra.iter().map(|e| e.0));
    new.push(block(
        vec![
            mov(p, at, EXEC, OWN_SAVED)?,
            step(
                p,
                at,
                NOP,
                vec![Reg::S(OWN_TRACED)],
                end_writes,
                Native::End { query, traced: Reg::S(OWN_TRACED), hits: u.hits.clone(), distance: u.distance, extra: extra.clone(), all_hit },
            )?,
        ],
        ir::Exit::Jump(join),
    ));
    let to = |t: usize| -> Result<usize, String> {
        if t == end {
            Ok(commit_b)
        } else {
            clone_of.get(&t).copied().ok_or_else(|| "the test leaves another way".into())
        }
    };
    for &b in sub {
        let mut c = p.blocks[b].clone();
        for (k, i) in c.insts.iter_mut().enumerate() {
            if let Some(&cand) = loads.get(&(b, k)) {
                let dst = i.writes.iter().map(|w| w.0).find(|r| matches!(r, Reg::V(_))).ok_or("a load without a register")?;
                i.native = Some(Box::new(Native::Candidate { query, values: vec![(dst, cand)] }));
            }
        }
        c.exit = match c.exit {
            ir::Exit::Jump(t) => ir::Exit::Jump(to(t)?),
            ir::Exit::Branch { taken, not_taken } => ir::Exit::Branch { taken: to(taken)?, not_taken: to(not_taken)? },
            _ => return Err("the test ends the program".into()),
        };
        new.push(c);
    }
    if !unknown.is_empty() {
        note(format!("native trace: the test at {:#x} also reads {unknown:?} of the walk (left as before it)", p.blocks[start].offset));
    }
    ir::splice(p, r.header, entries, find, new).map_err(|e| e.to_string())
}

/// The register each value is of.
fn registers(p: &Program) -> HashMap<Value, Reg> {
    let mut m = HashMap::new();
    for &(r, v) in &p.inputs {
        m.insert(v, r);
    }
    for block in &p.blocks {
        for phi in &block.phis {
            m.insert(phi.value, phi.reg);
        }
        for inst in &block.insts {
            for &(r, v) in &inst.writes {
                m.insert(v, r);
            }
        }
    }
    m
}

/// An operand as the region is entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Known {
    /// A value defined before the region.
    Value(Value),
    /// A constant the region sets.
    Const(u32),
}

/// A traversal region of a program.
#[derive(Debug, Clone)]
pub struct Region {
    /// The loop header: the block the region is entered at.
    pub header: usize,
    /// Byte offset of the header's first instruction.
    pub offset: usize,
    /// Every block of the loop.
    pub blocks: Vec<usize>,
    /// The node tests in it, (block, instruction).
    pub tests: Vec<(usize, usize)>,
    /// The first node test's operands as they come into the region: node
    /// pointer, extent, origin x y z, direction x y z, inverse direction
    /// x y z (the 64-bit form has two node pointer dwords first). None where
    /// the loop computes the operand itself.
    pub ray: Vec<(Reg, Option<Known>)>,
    /// The first node test's structure descriptor (four dwords), likewise.
    pub descriptor: Vec<(Reg, Option<Known>)>,
    /// What the code after the region reads of what the region defined.
    pub outputs: Vec<(Reg, Value)>,
    /// Whether the region reads textures (alpha-tested hits).
    pub textures: bool,
    /// The edges leaving it: (block inside, block outside).
    pub exits: Vec<(usize, usize)>,
}

/// Where a value is defined.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Def {
    Input,
    Phi(usize, usize),
    Inst(usize, usize),
}

fn defs(p: &Program) -> HashMap<Value, Def> {
    let mut d = HashMap::new();
    for &(_, v) in &p.inputs {
        d.insert(v, Def::Input);
    }
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, phi) in block.phis.iter().enumerate() {
            d.insert(phi.value, Def::Phi(b, i));
        }
        for (i, inst) in block.insts.iter().enumerate() {
            for &(_, v) in &inst.writes {
                d.insert(v, Def::Inst(b, i));
            }
        }
    }
    d
}

/// An inline constant's or literal's bits.
fn constant(o: &Operand) -> Option<u32> {
    Some(match *o {
        Operand::Literal(x) => x,
        Operand::Const(c @ 128..=192) => u32::from(c - 128),
        Operand::Const(c @ 193..=208) => (-i32::from(c - 192)) as u32,
        Operand::Const(c @ 240..=247) => [0.5f32, -0.5, 1.0, -1.0, 2.0, -2.0, 4.0, -4.0][usize::from(c - 240)].to_bits(),
        Operand::Const(248) => 0x3E22_F983,
        _ => return None,
    })
}

/// Immediate-dominator sets, iteratively: `dom[b]` holds every block that
/// dominates `b`.
fn dominators(p: &Program) -> Vec<HashSet<usize>> {
    let n = p.blocks.len();
    let all: HashSet<usize> = (0..n).collect();
    let mut dom: Vec<HashSet<usize>> = (0..n).map(|b| if b == 0 { HashSet::from([0]) } else { all.clone() }).collect();
    let mut changed = true;
    while changed {
        changed = false;
        for b in 1..n {
            let preds = &p.blocks[b].preds;
            let mut new: Option<HashSet<usize>> = None;
            for &q in preds {
                new = Some(match new {
                    None => dom[q].clone(),
                    Some(s) => s.intersection(&dom[q]).copied().collect(),
                });
            }
            let mut new = new.unwrap_or_default();
            new.insert(b);
            if new != dom[b] {
                dom[b] = new;
                changed = true;
            }
        }
    }
    dom
}

/// The natural loops, by header: every block of each.
fn loops(p: &Program) -> HashMap<usize, HashSet<usize>> {
    let dom = dominators(p);
    let mut by_header: HashMap<usize, HashSet<usize>> = HashMap::new();
    for (u, block) in p.blocks.iter().enumerate() {
        for h in block.exit.successors() {
            if !dom[u].contains(&h) {
                continue;
            }
            // Back edge u -> h: what reaches u without passing h.
            let body = by_header.entry(h).or_insert_with(|| HashSet::from([h]));
            let mut stack = vec![u];
            while let Some(x) = stack.pop() {
                if body.insert(x) {
                    stack.extend(p.blocks[x].preds.iter().copied());
                }
            }
        }
    }
    by_header
}

fn is_test(name: &str) -> bool {
    name.starts_with("image_bvh")
}

// A value as the region is entered: an outside definition, a constant
// or copy the region makes before its first node test, or a phi's
// argument along the first iteration (the header's from outside, an
// inner block's from its forward predecessors when they agree).
fn entering(v: Value, at: &At, seen: &mut HashSet<Value>) -> Option<Known> {
    let (p, body) = (at.p, at.body);
    match *at.defs.get(&v)? {
        Def::Input => Some(Known::Value(v)),
        Def::Inst(b, _) | Def::Phi(b, _) if !body.contains(&b) => Some(Known::Value(v)),
        Def::Inst(b, i) => {
            let inst = &p.blocks[b].insts[i];
            // A select whose two sides are the same as the region is
            // entered (the per-lane walks put the world's ray back
            // with one when they leave an instance).
            if inst.name() == "v_cndmask_b32"
                && let Fields::Valu(v) = &inst.fields
                && v.src.len() == 3
                && v.neg | v.abs == 0
                && v.sdwa.is_none()
                && v.dpp.is_none()
            {
                let side = |o: &Operand, seen: &mut HashSet<Value>| match *o {
                    Operand::Vector { reg, dwords: 1 } => entering(inst.read(Reg::V(reg))?, at, seen),
                    Operand::Scalar { code, dwords: 1 } => entering(inst.read(Reg::S(code))?, at, seen),
                    ref c => constant(c).map(Known::Const),
                };
                let a = side(&v.src[0], seen);
                let b = side(&v.src[1], seen);
                return match (a, b) {
                    (Some(a), Some(b)) if a == b => Some(a),
                    _ => None,
                };
            }
            let src = match &inst.fields {
                Fields::Sop { src, .. } if src.len() == 1 => &src[0],
                Fields::Valu(valu)
                    if valu.src.len() == 1
                        && valu.neg | valu.abs == 0
                        && !valu.clamp
                        && valu.omod == 0
                        && valu.sdwa.is_none()
                        && valu.dpp.is_none() =>
                {
                    &valu.src[0]
                }
                _ => return None,
            };
            match (inst.name(), src) {
                ("s_mov_b32" | "v_mov_b32", Operand::Scalar { code, dwords: 1 }) => entering(inst.read(Reg::S(*code))?, at, seen),
                ("v_mov_b32", Operand::Vector { reg, dwords: 1 }) => entering(inst.read(Reg::V(*reg))?, at, seen),
                ("s_mov_b32" | "v_mov_b32", o) => constant(o).map(Known::Const),
                ("s_brev_b32", o) => constant(o).map(|x| Known::Const(x.reverse_bits())),
                ("s_not_b32", o) => constant(o).map(|x| Known::Const(!x)),
                _ => None,
            }
        }
        Def::Phi(b, k) => {
            if !seen.insert(v) {
                return None;
            }
            let block = &p.blocks[b];
            let mut found: Option<Known> = None;
            for (i, &q) in block.preds.iter().enumerate() {
                let first = if b == at.header { !body.contains(&q) } else { !at.dom[q].contains(&b) };
                if !first {
                    continue;
                }
                let x = entering(block.phis[k].args[i], at, seen)?;
                match found {
                    None => found = Some(x),
                    Some(y) if y == x => {}
                    Some(_) => return None,
                }
            }
            found
        }
    }
}

/// What [`regions`] looks operands up in.
struct At<'a> {
    p: &'a Program,
    defs: &'a HashMap<Value, Def>,
    body: &'a HashSet<usize>,
    header: usize,
    dom: &'a [HashSet<usize>],
}

/// The traversal regions of `p`, in code order.
pub fn regions(p: &Program) -> Vec<Region> {
    let doms = dominators(p);
    let loops = loops(p);
    let defs = defs(p);
    let mut out: Vec<Region> = Vec::new();
    for (b, block) in p.blocks.iter().enumerate() {
        for (i, inst) in block.insts.iter().enumerate() {
            if !is_test(inst.name()) {
                continue;
            }
            // The outermost loop around it.
            let Some((&header, body)) = loops.iter().filter(|(_, body)| body.contains(&b)).max_by_key(|(_, body)| body.len()) else {
                continue;
            };
            if let Some(r) = out.iter_mut().find(|r| r.header == header) {
                r.tests.push((b, i));
                continue;
            }
            let mut blocks: Vec<usize> = body.iter().copied().collect();
            blocks.sort_unstable();
            out.push(Region {
                header,
                offset: p.blocks[header].offset,
                blocks,
                tests: vec![(b, i)],
                ray: Vec::new(),
                descriptor: Vec::new(),
                outputs: Vec::new(),
                textures: false,
                exits: Vec::new(),
            });
        }
    }
    for r in &mut out {
        r.tests.sort_by_key(|&(b, i)| (p.blocks[b].offset, i));
        let body: HashSet<usize> = r.blocks.iter().copied().collect();
        let at = At { p, defs: &defs, body: &body, header: r.header, dom: &doms };
        let entering = |v: Value| entering(v, &at, &mut HashSet::new());
        // What a register holds as the region is entered, where the test's
        // own value is not known that way (the per-lane walks merge the
        // instance's ray into the same registers in the loop): the header's
        // phi of it, along the way in.
        let header = &p.blocks[r.header];
        let on_entry = |reg: Reg| -> Option<Known> {
            let phi = header.phis.iter().find(|ph| ph.reg == reg)?;
            let mut found = None;
            for (i, q) in header.preds.iter().enumerate() {
                if body.contains(q) {
                    continue;
                }
                let x = entering(phi.args[i])?;
                match found {
                    None => found = Some(x),
                    Some(y) if y == x => {}
                    Some(_) => return None,
                }
            }
            found
        };
        let (tb, ti) = r.tests[0];
        let test = &p.blocks[tb].insts[ti];
        if let Fields::Image { addr, rsrc, .. } = &test.fields {
            for a in addr {
                if let Operand::Vector { reg, dwords } = *a {
                    for k in 0..dwords {
                        let reg = Reg::V(reg + u16::from(k));
                        r.ray.push((reg, test.read(reg).and_then(entering).or_else(|| on_entry(reg))));
                    }
                }
            }
            if let Operand::Scalar { code, dwords } = *rsrc {
                for k in 0..dwords {
                    let reg = Reg::S(code + k);
                    r.descriptor.push((reg, test.read(reg).and_then(entering).or_else(|| on_entry(reg))));
                }
            }
        }
        let inside = |v: &Value| match defs.get(v) {
            Some(Def::Phi(b, _)) | Some(Def::Inst(b, _)) => body.contains(b),
            _ => false,
        };
        let mut outputs: Vec<(Reg, Value)> = Vec::new();
        for (b, block) in p.blocks.iter().enumerate() {
            if body.contains(&b) {
                continue;
            }
            // (A value may pass blocks outside before a phi takes it.)
            for phi in &block.phis {
                for &v in &phi.args {
                    if inside(&v) && !outputs.contains(&(phi.reg, v)) {
                        outputs.push((phi.reg, v));
                    }
                }
            }
            for inst in &block.insts {
                for &(reg, v) in &inst.reads {
                    if inside(&v) && !outputs.contains(&(reg, v)) {
                        outputs.push((reg, v));
                    }
                }
            }
        }
        r.outputs = outputs;
        for &b in &r.blocks {
            for q in p.blocks[b].exit.successors() {
                if !body.contains(&q) {
                    r.exits.push((b, q));
                }
            }
        }
        r.textures = r.blocks.iter().any(|&b| {
            p.blocks[b].insts.iter().any(|inst| {
                let n = inst.name();
                (n.starts_with("image_sample") || n.starts_with("image_load") || n.starts_with("image_gather")) && !is_test(n)
            })
        });
    }
    out.sort_by_key(|r| r.offset);
    out
}

/// One line per region, for `victory shader-info` with
/// `VICTORY_TRAVERSAL_REPORT=1`.
pub fn report(p: &Program) -> Vec<String> {
    let reg = |r: &Reg| match r {
        Reg::V(n) => format!("v{n}"),
        Reg::S(EXEC) => "exec".into(),
        Reg::S(n) => format!("s{n}"),
        Reg::Scc => "scc".into(),
    };
    regions(p)
        .iter()
        .map(|r| {
            let known = |l: &[(Reg, Option<Known>)]| l.iter().filter(|x| x.1.is_some()).count();
            let shown = |l: &[(Reg, Option<Known>)]| {
                l.iter()
                    .map(|x| match x.1 {
                        Some(Known::Const(c)) => format!("{}={c:#x}", reg(&x.0)),
                        Some(_) => reg(&x.0),
                        None => format!("{}?", reg(&x.0)),
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let mut out: Vec<String> = r.outputs.iter().map(|x| reg(&x.0)).collect();
            out.sort();
            out.dedup();
            format!(
                "    traversal region at {:#06x}: {} blocks, {} node tests; ray {}/{} known as it enters ({}); descriptor {}/{} ({}); outputs {} ({}); textures {}",
                r.offset,
                r.blocks.len(),
                r.tests.len(),
                known(&r.ray),
                r.ray.len(),
                shown(&r.ray),
                known(&r.descriptor),
                r.descriptor.len(),
                shown(&r.descriptor),
                out.len(),
                out.join(" "),
                if r.textures { "yes" } else { "no" },
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use crate::dxbc::{Container, FourCC};

    /// A tool: with `VICTORY_RT_NATIVE_TRACE=1`, each container of
    /// `VICTORY_TRAVERSAL_DIR` translated as its hash (the file's name):
    /// what happened to its known regions, and whether Microsoft's
    /// validator takes the result.
    #[test]
    #[ignore = "a tool: VICTORY_TRAVERSAL_DIR=<folder>, VICTORY_RT_NATIVE_TRACE=1"]
    fn replace_folder() {
        let Some(dir) = std::env::var_os("VICTORY_TRAVERSAL_DIR") else { return };
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| Some(e.ok()?.path())).collect();
        files.sort();
        let mut validator = crate::emit::validator::Validator::load(crate::emit::validator::Validator::default_path().as_deref()).ok();
        for file in files {
            let name = file.file_stem().unwrap().to_string_lossy().to_string();
            let bytes = std::fs::read(&file).unwrap();
            let (r, notes) = super::with_shader(&name, || crate::emit::translate(&bytes));
            let what = match &r {
                Ok(shader) => {
                    let mut kinds: Vec<String> = shader.user_data.iter().map(|u| format!("{:?}", u.root)).collect();
                    kinds.sort();
                    kinds.dedup();
                    format!("{} bytes of DXIL; user data {}", shader.dxil.len(), kinds.join(" "))
                }
                Err(e) => format!("not translated: {e}"),
            };
            println!("{name}: {what}");
            for n in notes {
                println!("    {n}");
            }
            if let (Ok(shader), Some(v)) = (r, validator.as_mut()) {
                match v.validate(&mut shader.dxil.clone()) {
                    Ok(()) => println!("    validated"),
                    Err(e) => println!("    refused: {}", e.lines().take(4).collect::<Vec<_>>().join(" | ")),
                }
                if let Ok(out) = std::env::var("VICTORY_TRAVERSAL_OUT") {
                    std::fs::write(format!("{out}/{name}.dxil"), &shader.dxil).unwrap();
                }
            }
        }
    }

    /// A tool: `VICTORY_TRAVERSAL_DIR=<folder>` of `<hash>.bin` containers
    /// (`victory shader-info` with `VICTORY_SHADER_ONLY` and
    /// `VICTORY_SHADER_SAVE`): each one's regions, with their exits.
    #[test]
    #[ignore = "a tool: VICTORY_TRAVERSAL_DIR=<folder>"]
    fn report_folder() {
        let Some(dir) = std::env::var_os("VICTORY_TRAVERSAL_DIR") else { return };
        let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().filter_map(|e| Some(e.ok()?.path())).collect();
        files.sort();
        for file in files {
            let bytes = std::fs::read(&file).unwrap();
            let Ok(c) = Container::parse(&bytes) else { continue };
            let Some(part) = c.part(FourCC::DXIL).or(c.part(FourCC::ACCC)) else { continue };
            for n in crate::native::native_programs(part.data).unwrap_or_default() {
                let p = crate::ir::build(&n.code, n.wave64, n.vgprs).unwrap();
                println!("{}", file.file_stem().unwrap().to_string_lossy());
                for line in super::report(&p) {
                    println!("{line}");
                }
                let detail = std::env::var("VICTORY_TRAVERSAL_DETAIL").ok();
                let name = file.file_stem().unwrap().to_string_lossy().to_string();
                for r in super::regions(&p) {
                    let exits: Vec<String> = r.exits.iter().map(|&(a, b)| format!("{:#x}->{:#x}", p.blocks[a].offset, p.blocks[b].offset)).collect();
                    println!("      exits: {}", exits.join(" "));
                    if !detail.as_deref().is_some_and(|d| name.starts_with(d)) {
                        continue;
                    }
                    // What the code after reads of it as an operand (not the
                    // old value a lane-masked write keeps): register, first
                    // reader, its offset.
                    let body: std::collections::HashSet<usize> = r.blocks.iter().copied().collect();
                    let doms = super::dominators(&p);
                    let mut made: std::collections::HashMap<crate::ir::Value, crate::ir::Reg> = Default::default();
                    for &b in &r.blocks {
                        for ph in &p.blocks[b].phis {
                            made.insert(ph.value, ph.reg);
                        }
                        for i in &p.blocks[b].insts {
                            for &(reg, v) in &i.writes {
                                made.insert(v, reg);
                            }
                        }
                    }
                    let join = r.exits.first().map(|e| e.1).unwrap_or(0);
                    let mut walk = join;
                    for _ in 0..8 {
                        let jb = &p.blocks[walk];
                        if jb.insts.iter().all(|i| matches!(i.name(), "s_branch" | "s_nop"))
                            && let crate::ir::Exit::Jump(n) = jb.exit
                        {
                            walk = n;
                        } else {
                            break;
                        }
                    }
                    for ph in &p.blocks[walk].phis {
                        if ph.args.iter().any(|a| made.contains_key(a)) {
                            made.insert(ph.value, ph.reg);
                        }
                    }
                    let mut seen: Vec<crate::ir::Reg> = Vec::new();
                    let mut order: Vec<usize> = (0..p.blocks.len()).filter(|&b| doms[b].contains(&walk) && !body.contains(&b)).collect();
                    order.sort_by_key(|&b| p.blocks[b].offset);
                    for b in order {
                        for i in &p.blocks[b].insts {
                            let explicit: Vec<crate::ir::Reg> = {
                                let mut v = Vec::new();
                                let mut op = |o: &crate::gfx10::Operand| match *o {
                                    crate::gfx10::Operand::Vector { reg, dwords } => (0..dwords).for_each(|k| v.push(crate::ir::Reg::V(reg + u16::from(k)))),
                                    crate::gfx10::Operand::Scalar { code, dwords } => (0..dwords).for_each(|k| v.push(crate::ir::Reg::S(code + k))),
                                    _ => {}
                                };
                                match &i.fields {
                                    crate::gfx10::Fields::Valu(x) => x.src.iter().for_each(&mut op),
                                    crate::gfx10::Fields::Sop { src, .. } => src.iter().for_each(&mut op),
                                    crate::gfx10::Fields::Flat { addr, data, .. } => addr.iter().chain(data.iter()).for_each(&mut op),
                                    crate::gfx10::Fields::Ds { addr, data, .. } => addr.iter().chain(data.iter()).for_each(&mut op),
                                    crate::gfx10::Fields::Buffer { addr, data, .. } => std::iter::once(addr).chain(data.iter()).for_each(&mut op),
                                    crate::gfx10::Fields::Image { addr, .. } => addr.iter().for_each(&mut op),
                                    _ => {}
                                }
                                v
                            };
                            for reg in explicit {
                                if let Some(x) = i.read(reg)
                                    && made.contains_key(&x)
                                    && !seen.contains(&reg)
                                {
                                    seen.push(reg);
                                    println!("        read after: {reg:?} by {} at {:#x}", i.name(), i.machine.offset);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
