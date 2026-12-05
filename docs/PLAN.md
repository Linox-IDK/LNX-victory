# Plan: frame rate on 8 GB NVIDIA cards

Measured on an RTX 5060 Ti 8 GB (PCIe 4.0 x8), Ryzen 5 9600X, Series S, DLSS Ultra
Performance, native RT, standing at the start of free roam. Each step is measured, kept only if
it beats the noise between identical runs, and written down here when it fails.

## Where the frame goes (2026-12-01)

Both sides are near full at about 23 fps (43 ms a frame):

| Side | Time a frame | What |
| --- | --- | --- |
| Submitting thread (CPU) | ~34 ms, 100 % busy | refreshes of host copies 11, copies in the card's memory 7, write watch 4, the rest small |
| Card | ~33-35 ms, ~90 % busy | the title's ~235 lists |

### The card: many tiny jobs, each behind a wait

- `VICTORY_CARD_METER_PIPELINES=1`: 38 ms in **1,495 pipeline bindings of 1,501 pipelines**. The
  largest is 1.4 ms, most are 20-300 us. No single shader is the problem.
- `VICTORY_BARRIER_STATS=1`, per frame: about **2,550 dispatches** (1,145 direct, 1,400
  indirect), **2,550 `ResourceBarrier` calls**: 860 global UAV, 1,750 per-resource UAV,
  2,500 transitions.
- Of the title's 860 UAV waits: 68 needed, 11 provably redundant, **428 unknown** (bindings by
  title address, dynamically indexed or placed views), 190 next to draws/copies, 134 at list ends.
- 453 dispatches a frame run alone between two waits. At 640x360 each job is small, so the card
  mostly fills and drains between waits.

## Steps

0. **Fair test.** `E:\XCL\ab-run.ps1`: same spawn, 90 s settle, 60 s measure, fps, CPU ms, card
   ms and draws. Run the plain build three times to know the noise.
1. **Card: fewer waits.**
   - Find who makes the 1,750 per-resource UAV barriers and 2,500 transitions (the title or
     the layer) and drop the layer's own that guard nothing.
   - Resolve the 428 "unknown" waits: bindings by title address can be matched to the title
     buffers' ranges, which the layer knows; a proven-redundant wait is dropped.
   - Try `VICTORY_NARROW_BARRIERS` (place, groups, legacy, sync) one at a time.
   - Goal: card time from ~34 to under 28 ms.
2. **CPU: less syncing.** Skip refreshes of memory the title never writes after load; cheaper
   write watch. Goal: submitting thread under 26 ms.
3. **Stability.** 20-minute drive, watch card memory (fxceless freed empty RT pools after
   running out at 13.6 min with their native RT).
4. **Look.** Shadow blob, hair grain, dark forearm.

### Step 1 results (2026-12-01): the waits are not what holds the card

`ab-run.ps1` now scores frames under and over 8,000 draws apart (the same spawn gives 5,500 or
11,000 draws a frame from run to run). Identical runs differ by about 0.5 fps.

`VICTORY_BARRIER_STATS=1` now also names where in our code each barrier is recorded:

| Source a frame | Calls | Barriers |
| --- | --- | --- |
| clamp passes of indirect executions (`indirect/batch.rs`) | 406 | 1,016 per-resource UAV, 406 transitions |
| the title's waits (`list.rs`) | 793 | 793 global UAV |
| the title's state changes (`list.rs`) | 569 | 569 transitions |
| copies in the card's memory (`host.rs`, one list) | 16 | 774 per-resource UAV |
| state preludes (`host.rs`) | 70 | 765 transitions |

| Run (fps under / over 8k draws) | Barriers changed | fps |
| --- | --- | --- |
| base, twice | | 22.2-22.4 / 16.3-16.6 |
| `VICTORY_QUIET_WAITS=1` + `VICTORY_WAIT_SHARE=1`, twice | per-resource UAV 1,793 -> 1,000 | 22.5-23.2 / 15.8-17.7 |
| + `VICTORY_GROUP_WAITS=named` | title's global waits unchanged (788) | 22.5 / 17.0 |
| + `VICTORY_INDIRECT_BATCH=3` | about the same | 23.2 / 17.2 |

About 800 fewer barriers a frame made no difference beyond the noise. The card's time goes to
the jobs themselves (about 2,500 small dispatches and executions a frame) or to something the
list timestamps do not separate (cross-queue fence waits inside lists). Next: time one frame's
work by kind with `VICTORY_GPU_TIMING`, and look at the 1,400 indirect executions a frame.

### Step 2 first results (2026-12-01): moving work to a second thread is eaten by the refreshes

| Run (fps under / over 8k draws) | Submitting thread | fps |
| --- | --- | --- |
| base (`VICTORY_RELAY=1`, the launcher's) | ~33-35 ms | 22.2-22.4 / 16.3-16.6 |
| `VICTORY_RELAY=2` | 37.6 ms | 21.1 / 16.5 |
| `VICTORY_RELAY=2` + `VICTORY_SUBMIT_SPLIT=1` | 34.7 ms, of it 4.5 ms moved to the sending thread | 21.2 / 17.2 |

The split works (card-copy recording 2.9 ms and queueing 1.6 ms go to a thread of their own),
but the refreshes grew by as much (13.4 ms against 8-11): the submitting thread prepares the
next submission sooner and finds more to refresh. The submitting thread's 4.1 ms of waits for
fetches are on the relay thread, not on it.

What is left is the refreshes themselves: 7,000-9,000 a frame, 85 % known to copy nothing,
about 1,100 that copy, some 59 MB of title memory a frame. Cutting that needs the card to read
title memory where it is (no copy), the redesign the memory model calls for. `VICTORY_PORT_CONSTANTS=1`
places nothing today ("not one stretch of a section").

### Step 2b (2026-12-01): which memory the refreshes copy

`VICTORY_REFRESH_TELL=1`: 45.8 MB a frame over 950 host copies, and **one of them is 43 %:
the title's 174 MB buffer at 0xb10000 (its ring of constants), 19.9 MB a frame in 11
refreshes**. The next ones are 1 MB or less each.

Renderer port 1 (`VICTORY_PORT_CONSTANTS`, `port.rs`) was made for exactly this buffer: the
card reads it where the title has it, no copy. Here it is refused, "Scattered": the buffer is
two views of one section in swapped order (0xb10000+27 MB = section offset 0x9e00000,
0x2610000+147 MB = offset 0). xmem's `arrange` puts the pages in address order only when
`VICTORY_PORT_CONSTANTS=1` is set for xmem too (it is off unset). But `xmem.rs` records that
with it working the card read the ring over the bus: **2.6-3.3 fps against 18.5-18.9**. So in
place in the PC's memory is a loss for this buffer.

The other way round: the ring in the card's memory, written by the CPU through the BAR. This PC
has Resizable BAR on (BAR1 8,192 MiB). Untested switches for it: `VICTORY_WC_BAR`,
`VICTORY_SEND_BAR`, `VICTORY_WINDOWS_BAR_MB`.

`VICTORY_WC_BAR=1` tested: **slower, 20.2 / 15.6 fps** (base 22.4 / 16.3). The card got
lighter (83 % busy against 91), but the refreshes still run: they now write the 174 MB ring's
changes into card memory through the bus (26 MB a frame in 15 refreshes, 12.1 ms against 8-10).
The switch moves where the copy lands, not the copy. `VICTORY_SEND_BAR` is documented as a loss
for the same reason (8-9 ms of filling against 3). The real gain needs the title to write the
ring where the card reads it, with no refresh at all: the title's own pages of that buffer
backed by card memory, which the CPU must then never read back.

### Step 3 (2026-12-01): the drops are pipelines compiled in play

Over today's runs the frame-time lines show **4-5.4 s freezes in nearly every run** and
600-800 ms drops: "a pass over the screen was waited for ... ms=5277", a pipeline made the
first time a draw wants it (a different one each run), with the PC under 1 GB of free memory,
where the memory guard lets driver compiles start one at a time.

Why: the preload warms only **the pipelines used by earlier runs: 2,389 of the 83,561 in the
book** ("Pipeline warm-up: only pipelines used by earlier runs (--all warms every known
pipeline)"). Every other one is compiled in play. The book itself is complete (it stops
growing because the title creates nothing new).

Fixed: `-WarmAll` (launcher option, `victory preload --all`) once: 72,061 pipelines in 21 minutes,
the driver's cache +1.5 GB. The next run, same spot: 0 in-play pipeline waits, longest frame 131 ms
(before: 4,000-5,400), 3 frames over 100 ms in 188 s. Still to check: a long drive.

## Tried, no gain (do not repeat)

| Switch | Result |
| --- | --- |
| `VICTORY_RANGE_MEMO`, `VICTORY_REFRESH_FRONT`, `VICTORY_WIDE_THREADS=6` | no change |
| `VICTORY_CARD_BUFFERS_MB=2048` (+ `VICTORY_TEXTURE_ROOM_PERCENT=70`) | all 3,420 title buffers (947 MB) were already on the card |
| `VICTORY_CARD_WINDOWS_MB=768` | 770 MB of windows moved to the card, card time unchanged: the bus is not the limit |
| `VICTORY_QUIET_WAITS=1`, `VICTORY_WAIT_SHARE=1`, `VICTORY_GROUP_WAITS=named`, `VICTORY_INDIRECT_BATCH=3` | fewer barriers, fps within noise (step 1 above) |
| `VICTORY_RELAY=2`, with or without `VICTORY_SUBMIT_SPLIT=1` | within noise or slower (step 2 above) |
| `VICTORY_WC_BAR=1` | slower: 20.2 / 15.6 (step 2b above) |
| `VICTORY_ASK_FIRST=1` + `VICTORY_OFF_LINE=1` | +3 %, kept |

## The last shader that does not translate (2026-12-02)

`shadowmask:CS_TraceShadowRays_FullAdaptive` (`#dbdbf36298727135`, wave32 compute), refused
at `0xae80`: "a lane mask holding lanes elsewhere read as data". It is preloaded but no run
binds it (8 logs of 2026-12-02), so nothing on screen waits for it.

Cause: the title's compiler reuses `s27`. In two loops (`0x1ebc`-`0x2200`, `0x4a0c`-`0x4d50`)
it holds a saved EXEC; elsewhere data (`0x1414`, `0x4c64`, `0x881c`). The join at `0x8888`
mixes both, so `structure.rs` (`join`: one derived argument makes the phi a mask) calls it a
mask; `s31 = s27 & 0x1fffff` (`0x9a38`) and `s35 = s32 | s31` (`0x9c84`) follow, and
`v_cmp_ne_u32 vcc, s35, v62` (`0xae74`) reads `s35` as a number. A mask built from a join
is not in `active`, so `mask_dword` refuses.

A fix: give such values a number instead of a ballot, through the joins (data arguments as
they are, mask arguments balloted where written; both loop masks are `active` there). That
means numeric phis in lowering, not done: no visible gain while the shader is not used.
`VICTORY_TRANSLATE_ONLY=dbdbf36298727135 victory translate --pipelines` shows it alone;
`VICTORY_SHADER_ONLY=... victory shader-info --disasm <shaders.rpf>` lists its code.
