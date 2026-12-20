# pkgp

A pkgj-style game launcher for the Sony PSP, written in Rust with
[`rust-psp`](https://github.com/overdrivenpotato/rust-psp).

pkgp combines plain ISO 9660 images already on the Memory Stick (or PSP Go
internal storage) with entries from a NoPayStation `PSP_GAMES.tsv` index. NPS
entries can be queued, downloaded over HTTP, decrypted and repackaged on-device
into `ISO/<title-id>.iso`, then launched. Local images are launched through the
custom firmware's `SystemCtrlForUser` API, using the same launch sequence as
ARK-4's `arkMenu`.

The platform-independent core includes PSP PKG/PSAR decryption:
AES-128/CTR/CMAC, the PSP AMCTRL block cipher, LZRC decompression, PKG header
and item-table parsing, and streaming `USRDIR/CONTENT/EBOOT.PBP` PSAR → ISO
extraction. The PSP binary adds the paginated NPS/library browser, search
keyboard, region and sort controls, a background multi-item download queue and
resumable HTTP Range transfers.

## Installing

Prebuilt releases are published on the
[GitHub Releases page](https://github.com/Uinelj/pspkgj/releases). The latest
release is `v0.3.4`, which provides a ready-to-copy PSP zip package
(`pkgp-v0.3.4-psp.zip`), the raw `pkgp-v0.3.4.EBOOT.PBP`, and `sha256sums.txt`.

Requirements:

- A PSP with custom firmware that provides ARK-4's `SystemCtrlForUser` API for
  launching ISOs. pkgp is unsigned homebrew, so it must be launched from a
  CFW/HEN environment; see [Firmware requirements](#firmware-requirements).
- A Memory Stick (`ms0:`) or PSP Go internal storage (`ef0:`).
- A USB cable or Memory Stick reader to copy files over.
- For NPS downloads, a Wi-Fi network already configured in the PSP's Network
  Settings.

Install steps:

1. Download `pkgp-<version>-psp.zip` (recommended) or the raw
   `pkgp-<version>.EBOOT.PBP`, plus `sha256sums.txt`, from the release.
   Optionally verify the zip checksum:

   ```sh
   shasum -a 256 pkgp-v0.3.4-psp.zip
   ```

   On Linux use `sha256sum` instead of `shasum -a 256`. The value should match
   the entry in `sha256sums.txt`.

2. Connect the PSP to your computer over USB and enable **USB Connection**
   from the PSP XMB, or mount the Memory Stick with a card reader. On macOS
   the mounted card usually appears as `/Volumes/PSP`.

3. Install the homebrew into `PSP/GAME/pkgp/`:

   - **Ready-to-push zip:** extract `pkgp-v0.3.4-psp.zip` at the root of the
     Memory Stick (or PSP Go storage). It already contains the correct path
     `PSP/GAME/pkgp/EBOOT.PBP`:

     ```sh
     unzip pkgp-v0.3.4-psp.zip -d /Volumes/PSP
     ```

   - **Raw EBOOT:** create the folder and copy the versioned download renamed
     to `EBOOT.PBP`:

     ```sh
     mkdir -p /Volumes/PSP/PSP/GAME/pkgp
     cp pkgp-v0.3.4.EBOOT.PBP /Volumes/PSP/PSP/GAME/pkgp/EBOOT.PBP
     ```

   Final locations:

   - PSP Memory Stick: `ms0:/PSP/GAME/pkgp/EBOOT.PBP`
   - PSP Go internal storage: `ef0:/PSP/GAME/pkgp/EBOOT.PBP`

   The folder name `pkgp` and the file name `EBOOT.PBP` are required for the
   PSP XMB to show the homebrew.

4. Safely eject/unmount the PSP, then launch **Game → Memory Stick → pkgp**
   (on a PSP Go it appears under **System Storage**).

5. Optional content can be added before or after first launch:

   - Local ISO/CSO/IMG images: `ms0:/ISO/` or `ef0:/ISO/` (subfolders up to four
     levels deep).
   - NoPayStation index: `ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv` (or `ef0:` on a PSP
     Go).
   - Icons: `ms0:/PSP/GAME/pkgp/icons/<TITLEID>.png` or `.thumb`, locally
     extracted `ICON0.PNG` from ISOs, or an optional `icons.txt` HTTP icon pack
     URL.

   After adding ISOs or updating `PSP_GAMES.tsv`, press **Triangle** in pkgp to
   rescan.

The `SystemCtrlForUser` launch path targets ARK-4, mirrors ARK-4's `arkMenu`
sequence, and still has real-hardware validation caveats documented below.

## Building

Requirements:

- A Rust nightly toolchain with the `rust-src` component (`rust-toolchain.toml`
  pins `nightly-2026-10-01`).
- [`cargo-psp`](https://github.com/overdrivenpotato/rust-psp):
  `cargo install cargo-psp`.

Build the release EBOOT:

```sh
cargo psp --release
```

The packaged homebrew is written to:

```text
target/mipsel-sony-psp/release/pkgp.EBOOT.PBP
```

Copy it to the PSP as `ms0:/PSP/GAME/pkgp/EBOOT.PBP` (or onto `ef0:` on a
PSP Go). The debug build with symbols is available from `cargo psp`; prefer the
release build for normal use.

The nightly toolchain prints harmless `linking abicalls code with
non-abicalls code` warnings from `rust-lld`; upstream `rust-psp` examples
show the same warnings with this toolchain.

### Releases and CI

Pushing a version tag matching `v*` (for example `v0.3.4`) triggers the
`Build and Release PSP Homebrew` GitHub Actions workflow. It installs Rust
nightly with `rust-src` plus `cargo-psp 0.2.10`, runs `cargo host-test`,
builds the release EBOOT with `cargo psp --release`, uploads a workflow
artifact, and creates the matching GitHub Release with:

- `pkgp-<tag>-psp.zip` — ready-to-extract package containing
  `PSP/GAME/pkgp/EBOOT.PBP`
- `pkgp-<tag>.EBOOT.PBP` — raw release EBOOT
- `sha256sums.txt` — checksums for both downloads

The current tagged release is `v0.3.4`. Extract the zip at the root of the
Memory Stick (or PSP Go storage), or copy the raw EBOOT to
`ms0:/PSP/GAME/pkgp/EBOOT.PBP` / `ef0:/PSP/GAME/pkgp/EBOOT.PBP`.

## Usage

### Interface and pages

The UI is double-buffered in EDRAM: every frame is drawn into an off-screen
VRAM buffer and flipped at vblank, with an animated XMB-inspired blue wave
background, drifting motes, a sliding selection bar and a pulsing accent.
Fonts are rendered at 1/2 of the firmware glyph size (~9–10 px), so 17 rows
fit on screen while Japanese text remains readable. Cached 14×14 thumbnails
are drawn at 11×11 in rows and controls are tightened to match the smaller
type.

The top bar has three pages — **Library**, **Search** and **Queue** — switched
with **L/R**. It uses gradient active-tab pills, a live queue status pill
(`Waiting Wi-Fi...`, `DL 43% 1.8M/s`, `DL 43% 1.8M/s EX 12.6M`, `EX 12.6M`,
`2 pending`, `2 done`, `Cancelling...`) with a pulsing status dot, and
bordered installed/NPS counts. When an active
transfer needs the room, the status pill takes priority and the count pill
is hidden for that frame.

The UX is built around immediate, legible feedback:

- **Animated selection**: Library and Queue selection bars ease smoothly
  between rows with a moving sheen and pulsing accent; the Library page and
  Queue page both preserve scroll context.
- **Compact filter chips**: Region and Sort values sit in subtle rounded pills
  with highlighted values; Queue shows `Queue`, `Done` and `Failed` chips plus
  pending and free-space readouts (`1 pending  Free 1.4G`).
- **Action toasts**: non-destructive actions confirm in a temporary footer
  pill (sort/region changes, queued/removed items, rescans, Keyboard entry,
  search cleared, queue started/cancelled, cleared finished items, and newly
  completed ISOs).
- **Rich empty states**: a centered disc tile with a clear heading and next
  steps replaces bare text for empty libraries, filters, search results and
  queue.
- **Live queue feedback**: the top-bar dot pulses, Queue rows get a thin
  colored progress meter (a filled bar for downloads, a sliding segment while
  extracting), transfer speed (`15.4M/s`) appears in the top pill and Queue
  row, and the selected Queue footer shows full rate + ETA (`15.4 MB/s  ETA
  4s`). During APCTL startup a `Wi-Fi` badge and `Waiting Wi-Fi...` replace the
  percentage until the connection is online. Completed ISOs reload the Library
  with a confirmation toast.
- **Rounded icon tiles**: cached 14×14 thumbnails clipped and downsampled to
  11×11 rounded image slots with a subtle frame and a gradient placeholder
  glyph.
- **Contextual footer hints**: unavailable actions (e.g. Circle Search when no
  query, Square Remove on an active item) dim, and Circle opens Search from a
  filtered Library.

The library keeps the animated list with colored region badges, cached game
icons shown at 11×11, a queued status pip, source/size details and button
hints. It shows 17 rows and supports:

- **Square** cycles sort order: Name A-Z, Name Z-A, Size small, Size large,
  Region, Title ID.
- **Select** cycles the region filter: ALL, US, EU, JP, AS, IN.
- **Triangle** rescans local ISOs and `PSP_GAMES.tsv`, preserving selection.
- **Cross** on a local ISO launches it; on an NPS entry it adds/removes the
  game from the download queue (unless that queued entry is actively
  downloading/extracting).
- **Circle** opens the Search page when a search query is active.

The **Search** page uses the real PSP system keyboard (`sceUtilityOsk`, not
a custom grid). It shows a prominent search query card with a magnifier,
current query/placeholder, needs-attention pulse and live match count, followed
by a full-width preview of up to 15 results with the same region badges and
cached icons as the Library.

- **Cross** opens the PSP on-screen keyboard prefilled with the current query.
  The firmware keyboard provides language switching (L/R), Shift (Select),
  Space (Square), Delete (Circle), Finish (Start) and native button glyphs.
  On confirmation the query is applied, the view rebuilds, and pkgp returns to
  the filtered Library with a `Search: ...` toast.
- **Square** clears the query immediately.
- **Triangle** rescans the library/index using the current query.
- **Circle** returns to the Library.

Query matching is a case-insensitive substring search over game names and
title IDs, combined with the active region filter and sort order. The OSK
follows the console's system language parameter (with firmware language
switching still available), accepts up to 32 characters, and preserves the
initial query when cancelled. If `sceUtilityOskInitStart` fails, pkgp stays on
the Search page and shows a `PSP keyboard unavailable` toast rather than
losing input.

The **Queue** page lists each queued game with a colored status badge
(`Queued`, `Wi-Fi`, `Download`, `Ready`, `Extract`, `Done`, `Failed`), cached
icon, name and byte size/percentage plus live rate service, and the inline
activity meter. The selected row's details (or its error message) are shown
in the footer; active downloads add full speed and ETA there, and failed rows
show **`Details`** as the Cross action.

- **Cross** on a completed ISO launches it; on a failed item it opens the full
  **Task failed** details card (`Cross Retry`, `Circle Back`); on an idle queue
  item it starts/resumes the queue.
- **Square** removes a queued/done/failed item; **Triangle** clears done and
  failed entries; **Circle** cancels active background transfers, or returns to
  the Library when the queue is idle.

When any queued job fails, a warning toast appears immediately (`Failed: name
- open Queue for details`), the top-bar status pill shows the failed count,
and the failed row stays in the Queue until retried, removed or cleared.
Every failure is appended to a plain-text troubleshooting log at
`ms0:/PSP/GAME/pkgp/cache/errors.log` (or `ef0:` on a PSP Go), including the
title ID, game name, stage-prefixed error message (`Download:`, `Network:`,
`Extraction:`, `Launch:`, `Setup:`) and source URL. Common errors seen there
include Wi-Fi/APCTL failures, HTTP status codes (e.g. `Server returned HTTP
404`), size/resume mismatches, Memory Stick I/O or free-space errors, and
unsupported/PBP-only extraction errors.

The queue is persisted atomically to
`<device>:/PSP/GAME/pkgp/cache/queue.tsv` whenever entries are added, removed,
retried or change state. On the next launch queued/ready items are restored,
active transfers become `Queued` and resume automatically (with partial
`.pkg.part` files), while `Done` and `Failed` rows and their errors remain.
Deleting `queue.tsv` starts with an empty queue without touching downloaded
ISOs.

Before queueing or starting work, pkgp checks the storage device's free space
and reserves both the remaining PKG bytes and an equal workspace estimate for
the eventual ISO. If the queue would not fit, it refuses with a warning toast
such as `Not enough space: need 1.7G, free 1.4G` instead of failing later with
a Memory Stick write error. The Queue filter bar shows current free space
(`Free 1.4G`); extraction also re-checks free space before starting. The ISO
workspace reservation is an estimate because the final decompressed ISO size
is only known during extraction.

Put `.iso` images in `ms0:/ISO` (or `ef0:/ISO`); subdirectories are scanned up
to four levels deep. Start **pkgp** from the PSP's Game menu.

### NPS index and background queue

Place a NoPayStation `PSP_GAMES.tsv` index at:

```text
ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv
```

On a PSP Go, `ef0:/PSP/GAME/pkgp/PSP_GAMES.tsv` is also searched. Entries with
a plain `http://` download link and a non-zero size are shown alongside local
images. Unavailable catalog rows (`MISSING`, `CART ONLY`, or blank sizes) are
skipped. Older PKG layouts without an item-table metadata entry default to
offset 0.

**First-boot catalog fetch:** if no non-empty `PSP_GAMES.tsv` exists on either
device at startup, pkgp opens a `FIRST BOOT SETUP` progress screen. If APCTL
is not already online, it opens the PSP's native **Network Connection** wizard
(`sceUtilityNetconf` Connect AP action) so you can choose/connect a saved
Infrastructure Mode connection from PSP Network Settings. Make sure the WLAN
switch is ON. Once connected, pkgp fetches the official catalog from
`http://nopaystation.com/tsv/PSP_GAMES.tsv` into
`<device>:/PSP/GAME/pkgp/PSP_GAMES.tsv` (via a `.part` file, size/format
validation and atomic rename). Cancelling the wizard skips the fetch; a failed
connection offers **Cross Retry** or **Circle Skip** with the error code shown.
After skipping or a failure, **Triangle** retries the catalog fetch on demand.
The setup card shows the current phase (`Waiting for Wi-Fi...`, `Downloading
game list...`) and received bytes.

**PSP network prompt:** pressing **Cross** to queue a new NPS game, start a
queued retry, retry a failed item, or restore/resume a saved queue while
offline first opens the same native Network Connection wizard. Cancelling
leaves failed items intact, does not add a new item, or leaves a restored
queue paused for later (warning toast); connection failures show their error
code/toast. Once APCTL reports `GotIp`, transfers start and the top bar moves
from `Wi-Fi` / `Waiting Wi-Fi...` to live `DL %` speed/ETA. pkgp keeps one
network-stack reference alive for the session so the wizard and background
queue share the connected stack. The wizard is driven with a temporary GU
display list and double-buffer swap loop on pkgp's two EDRAM framebuffers
(same pattern as pkgi-psp and Apollo), then restores pkgp's CPU framebuffer.

**Installed-game scanning:** pkgp detects games already on the console so the
fetched catalog does not offer them as fresh downloads:

- Local images under `ms0:/ISO` / `ef0:/ISO` are matched by `PARAM.SFO` title ID
  (and by filename stem for compressed images), regardless of their filename.
- Installed `EBOOT.PBP` games under `ms0:/PSP/GAME/<folder>/EBOOT.PBP` or
  `ef0:/PSP/GAME/<folder>/EBOOT.PBP` are matched by reading `DISC_ID` from the
  PBP `PARAM.SFO` header.
- A matching catalog entry is merged with the installed copy into one row
  labeled **`INSTALLED`** instead of showing a duplicate local row. Installed
  ISO rows launch locally; installed PBP rows tell you to launch from the PSP
  XMB. The top-bar pill shows `N INSTALLED  M NPS`, where `M` counts catalog
  entries that are still downloadable.

A full NoPayStation `PSP_GAMES.tsv` has thousands of games. To stay within the
PSP's kernel object limit — `rust-psp`'s default allocator consumes a kernel
memory object per Rust allocation — the parser borrows fields from the TSV and
the PSP library keeps all displayed strings in one compact arena.

Text uses the PSP firmware's built-in PGF font library (`sceLibFont`),
selecting the Japanese font (`jpn0.pgf`) so Latin, kana and kanji names render
properly. Glyphs are rasterized once through `sceFontGetCharGlyphImage`,
downsampled with an area/bilinear filter to 1/2 size, and cached as 8-bit
alpha bitmaps blended into the framebuffer. If libfont or the
firmware font is unavailable, pkgp falls back to its bundled 8×8 ASCII bitmap
font (with non-ASCII characters shown as `?`).

Queueing is multi-select: press Cross on several NPS entries and the queue
starts immediately in the background. A dedicated queue-manager thread owns
the HTTP client and downloads the next queued package while a separate
extraction worker thread decrypts and repackages the previously downloaded
PKG. The shared queue is protected by a PSP semaphore; the UI thread keeps
browsing/searching and reads live status from it. While the queue is active,
decorative redraws are paced at roughly 30 fps so the single PSP CPU still has
time for the download/extraction threads; input-driven redraws remain prompt.

Each item uses:

- Partial package: `<device>:/PSP/GAME/pkgp/cache/<title-id>.pkg.part`
- Temporary ISO: `<device>:/ISO/<title-id>.iso.part`
- Final ISO: `<device>:/ISO/<title-id>.iso`

Queued downloads transition from `Wi-Fi` (`Waiting Wi-Fi...` in the top bar)
to `Download` when `sceNetApctl` reports `GotIp`, then report smoothed speed
and ETA in the top bar, Queue row and selected footer. Downloads resume
automatically when a partial file is present: pkgp sends an HTTP `Range:
bytes=<offset>-` request and appends when the server replies `206 Partial
Content`. If a server ignores Range and replies `200`, pkgp starts
the file over from byte zero. Downloaded size is checked against the catalog
entry. Cancelling from the Queue page stops the manager and current extraction
and keeps partial/completed packages for a future resume; a corrupt or
non-resumable extraction error removes the bad partial package. When an item
finishes, the temporary ISO is renamed atomically into place, the completed
package is removed, and the library reloads automatically while the UI keeps
running. Completed rows remain in the queue until launched, removed or cleared, and the
whole queue survives app restarts through `cache/queue.tsv`.

**Download speed tips:** pkgp reads 64 KiB at a time, coalesces writes to the Memory Stick, gives the queue manager higher CPU priority than extraction, and raises the CPU/bus clock to 333/166 MHz while running. Real PSP Wi-Fi is 802.11b, so realistic peak throughput is roughly 450–600 KB/s (not MB/s). If transfers are much slower:

- In PSP **Settings → Power Save Settings**, set **WLAN Power Save** to **Off** (often ~15% faster) and **Auto Sleep** to **Off** during large downloads.
- Keep the PSP close to the access point; use a router channel with little interference (1, 6 or 11) and leave 802.11b compatibility enabled.
- If another title is extracting while downloading, extraction is deprioritized in v0.3.4 but still shares Memory Stick bandwidth; letting it finish before queuing the next title can help.

The download screen reports actual `K/s`/`MB/s` received.

Wi-Fi uses the native PSP **Network Connection** wizard (`sceUtilityNetconf`
Connect AP) backed by saved Infrastructure Mode profiles through
`sceNetApctl`. Online PSP homebrew such as pkgi-psp and Apollo drive this
dialog by running a GU direct display list and `sceGuSwapBuffers()` each frame;
pkgp does the same on its two EDRAM buffers while the wizard is open, then
restores its own framebuffer. Direct APCTL reconnect remains a background
fallback if the link drops after starting. Only `http://` NPS links are
supported at present. A queue run also creates the `ISO` and cache directories
if they do not exist yet.

### Cached game icons

Icons are tiny 14×14 RGBA cached thumbnails rendered at 11×11 in Library rows,
Search previews and Queue rows. They are resolved lazily in this order:

1. `cache/icons/<ID>.thumb` — canonical on-device cache.
2. `icons/<ID>.thumb` or `icons/<ID>.png` — user-supplied offline icon pack.
3. `PSP_GAME/ICON0.PNG` read directly from a local ISO 9660 image.
4. Optional remote PNG: the first non-empty, non-`#` line of
   `PSP/GAME/pkgp/icons.txt` is either a URL template containing `{id}` (or
   `{title_id}`) or a base URL, in which case `<base>/<ID>.png` is fetched
   over plain `http://`.

`<ID>` is the title ID uppercased with hyphens omitted, so `NPEZ-00044` from
an ISO volume descriptor and `NPEZ00044` from an NPS catalog share one icon
cache entry. A `.thumb` file is 792 bytes: `PKGT`, width 14, height 14,
version 1, reserved 0, then 14×14 RGBA pixels.

The PC helper `tools/make_icon_pack.py` (requires Pillow) can build an
offline `.thumb` pack from a NoPayStation `PSP_GAMES.tsv` by fetching PSN
store cover art over HTTPS on the PC and writing `icons/<ID>.thumb`; copy that
folder to `ms0:/PSP/GAME/pkgp/icons/`. No remote icon request is made unless
`icons.txt` exists.

PNG icons are decoded by the host-tested `png` module (non-interlaced,
up to 384×384, max 256 KB, standard 8/16-bit RGBA/RGB/grayscale/indexed),
box-filtered to 14×14 and cached on the Memory Stick. Decoding runs in a
low-priority icon worker thread (priority 45 vs. 32 for the queue manager and
extractor). While the download queue is active the icon worker does no new
work and the UI only draws already-cached icons; new requests resume after the
queue finishes. Queue and icon HTTP clients share one reference-counted PSP
network stack, so a queue download can start without waiting for an in-flight
icon request; the icon fetch also observes the queue-running flag to stop
early. On PPSSPP's HLE HTTP implementation, `sceHttpSendRequest` may still block
the emulated CPU while an icon response is being received, so queue/network
concurrency should be verified on hardware.

### Controls

| Button | Library | Search | Queue |
| --- | --- | --- | --- |
| D-Pad Up / Down | Move selection | Move OSK cursor (while OSK open) | Move selection |
| D-Pad Left / Right | Move one page | Move OSK cursor (while OSK open) | Move one page |
| Cross | Launch installed ISO / toggle uninstalled NPS queue | Open PSP system keyboard | Launch Done item / Open Failed details / Start idle queue |
| Circle | Open Search when query active | Return to Library | Cancel active queue, or return to Library |
| Square | Cycle sort order | Clear query | Remove selected non-active item |
| Triangle | Rescan library; retries catalog fetch if missing | Same | Clear Done and Failed items |
| Select | Cycle region filter | — | — |
| Start | — | Finish while OSK is open | — |
| L / R | Switch pages (Library / Search / Queue) | Same | Same |
| Home | Exit (registered exit callback) | Same | Same |

D-pad directions repeat while held after a short initial delay. On a launch
failure screen, pressing Cross, Circle, Triangle or Start returns to the
previous page; local launch failures show the error code in hex. Cancelled or
failed queue items keep their error message, shown in the Queue footer and on
the status badge.

In PPSSPP's default keyboard layout, PSP Cross is **Z**, Circle is **X**,
Square is **A**, L/R page switching works with **Q/W** in the default mapping,
and the `X` in footer hints denotes the PSP Cross button glyph, not the
keyboard X key.

For uncompressed ISO images, pkgp reads the title and title ID from the
image's `PARAM.SFO` and volume descriptor, shows the region derived from the
title ID, and detects `EBOOT.OLD`. Files without readable metadata fall back to
their filename. Other image extensions recognised by ARK-4 (`img`, `cso`,
`zso`, `jso`, `dax`) are listed by filename and passed to the UMD driver.

## Firmware requirements

Launching ISOs relies on `SystemCtrlForUser`, which is provided by custom
firmware and loaded as a user module. The import table targets the NIDs
exported by **ARK-4**. ARK-4 is the tested/reference target; other custom
firmware builds (such as older PRO CFW versions) are not verified and may use
different NIDs. The launch path mirrors ARK-4's launcher and still needs
testing on real PSP hardware.

## Host tests

Platform-independent code lives in `src/lib.rs` and can be tested on the
host without the `psp` crate:

```sh
cargo host-test
```

This runs the unit tests (ISO 9660 reader, PARAM.SFO reader, title metadata,
regions, TSV parser, download paths/resume planning, AES/CMAC/AMCTRL, LZRC,
PKG/PSAR extraction) plus `tests/real_iso.rs`, which builds a real hybrid ISO
with `hdiutil` when available. The synthetic PKG/EBOOT fixture was also checked
against the reference `pkg2zip` unpacker: both produced byte-identical ISO
output.

## Emulator smoke testing (PPSSPP)

PPSSPP 2.0 can boot the homebrew and exercise the UI without a PSP. Install it
(macOS example: `brew install --cask ppsspp-emulator`), point `--memstick` at a
directory containing `PSP/GAME/pkgp/EBOOT.PBP`, test ISOs under `ISO/`, and an
optional `PSP_GAMES.tsv`. Ensure WLAN is enabled in PPSSPP's configuration
(`[Network] EnableWlan = True`) so APCTL reaches `GotIp`. Launch the PBP
directly:

```sh
PPSSPPSDL --windowed --graphics=software \
  --memstick=/path/to/memstick --escape-exit --no-save-config \
  /path/to/memstick/PSP/GAME/pkgp/EBOOT.PBP
```

If a PSP 6.61 firmware is installed in the NAND, PPSSPP 2.0 tries to run
`sceFont` from the firmware/fonts instead of its HLE. Since pkgp imports
`sceLibFont` directly and does not ship `libfont.prx`, pass `--force-hle=1`
to keep PPSSPP's HLE font (or use a NAND without firmware fonts); otherwise
pkgp falls back to its 8×8 ASCII bitmap font.

Smoke tests with the release build covered:

- Combined local ISO + NPS list, compact 17-row dense layout (half-scale fonts
  and 11×11 icons), headers/counts, selection, sliding highlight, region
  filters and all sort modes.
- Search with the native PSP system keyboard (`sceUtilityOsk`): opened via
  Cross, navigated/typed with the firmware OSK, confirmed via its Finish
  action, returned to the filtered Library with a query toast, empty-state
  rendering, Square clear, and Circle-to-Search from a filtered Library.
  PPSSPP's Vulkan backend rendered the HLE OSK overlay; the software backend
  did not display the PPGe overlay in this smoke setup.
- UX polish smoke pass: filter chips, action toasts, queue inline progress
  bars, queue highlight slides, search result icons/zebra rows, empty states,
  and contextual footer hints.
- Queue ergonomics smoke pass: explicit `Wi-Fi` / `Waiting Wi-Fi...` phase,
  live rate in the top bar and Queue row (`DL 20% 15.4M/s`), ETA in the
  selected Queue footer (`15.4 MB/s  ETA 4s`), free-space readout (`Free
  1.4G`), and a 900 MB catalog entry rejected before queueing with
  `Not enough space: need 1.7G, free 1.4G`.
- Queue persistence: killed pkgp while a synthetic download was still queued
  (`PKGPQ1` / status `Q` in `cache/queue.tsv`), relaunched, and it restored the
  row, showed the queue count, resumed automatically and finished with
  `queue.tsv` updated to `D` and the ISO present. A later launch restored the
  completed row from disk.
- Queue failure reporting with a 404 fixture: warning toast on the Library,
  `1 failed` top-bar status, failed row in Queue with inline error footer,
  `Details` action opening the full Task failed card, retry re-running the
  failed item, and the exact stage-prefixed error + URL appended to
  `cache/errors.log`.
- Native PSP Network Connection wizard with temporary GU buffering on fresh
  memsticks: the wizard auto-connected through PPSSPP's HLE APCTL, then
  first-boot downloaded and validated `PSP_GAMES.tsv` (1821 entries). Pressing
  Cross to queue an NPS item on another fresh memstick likewise opened the
  wizard, connected, and completed the synthetic PKG → ISO download/conversion.
- First-boot catalog fetch against the live HTTP NoPayStation endpoint on an
  empty memstick: `FIRST BOOT SETUP` progress screen, successful download of
  the ~650 KB `PSP_GAMES.tsv`, validation/rename and automatic library load
  (1821 downloadable entries). Also verified installed-game marking with an
  arbitrary-named local `Age of Zombies.iso` and a synthetic
  `PSP/GAME/NPHG00061/EBOOT.PBP` `PARAM.SFO` `DISC_ID`: the catalog merged
  those into `INSTALLED` rows and showed `2 INSTALLED  1819 NPS` with 1821
  total rows.
- Multi-select queueing with Cross, automatic background start, live top-bar
  status (`DL %`, `EX bytes`, pending/done), auto-reload when ISOs complete,
  queue removal/clearing and launching Done rows (to the emulator's launch
  boundary).
- Parallel pipeline: while item one extracts, item two downloads concurrently
  from a delayed local HTTP server; top bar shows `DL ... EX ...` at the same
  time. Cancelling from the Queue page stops both and preserves complete
  partial packages; resuming extracts them without re-downloading.
- Fresh memstick without `ISO/` or cache directories: queue creates the
  directories and completes synthetic PKG → ISO extraction.
- Cached icons: local `icons/<ID>.png` pack decoding, optional remote
  `icons.txt` PNG fetch, local ISO `PSP_GAME/ICON0.PNG` extraction, canonical
  `NPEZ00044.thumb` cache creation, icons in Library/Search/Queue rows, and
  queue downloads completing after an icon HTTP client has already been
  created. `tools/make_icon_pack.py` was verified against PSN cover art for a
  catalog entry and its 792-byte output matches the `.thumb` format.
- Full NPS download, PKG → ISO repackaging (byte-identical to expected ISO),
  Range/resume handling, HTTP error handling, unknown-metadata fallback and
  the live NoPayStation catalog (2,463 lines, ~650 KB; 1,821 downloadable
  entries) with Japanese `jpn0.pgf` glyphs.
- Large-download fallback for PPSSPP's HLE HTTP cap: a real catalog package
  over 64 MiB (`UCES00302`, 694 MB) streamed past 75 MB with progress and
  bounded 8 MiB Range requests in PPSSPP software rendering (canceled after
  crossing the old cap). Previously that HLE path failed immediately with
  `Download stopped at 0 of 694266912 bytes`.
- A real free demo from that catalog (`NPHG00061`, 14.8 MB) downloaded from
  Sony's CDN, unpacked to a 132,874,240-byte ISO whose SHA-256 matches
  reference `pkg2zip`. Older demo PKGs omit metadata entry 13; their item
  table defaults to offset 0. PBP-only demos (such as `NPHG00005`) contain no
  `NPUMDIMG` PSAR and cannot be repackaged into an ISO.

PPSSPP 2.0's HTTP HLE buffers each response in memory and refuses bodies over
64 MiB. For large catalog packages, `pkgp` first tries the normal streaming
request; if that returns an empty body (the HLE cap), it transparently retries
with bounded `Range: bytes=start-end` requests of 8 MiB and appends each chunk
to the partial `.pkg.part` file. This is why large titles such as `UCES00302`
and Ape Quest Prologue can now download in PPSSPP instead of stopping at byte
zero. Real PSP hardware uses the normal streaming path, and any interrupted
chunked download remains resumable from the bytes already on disk.

PPSSPP's HLE OSK overlay was verified with the Vulkan backend; the software
renderer used for fast animation tests did not display the PPGe textured OSK
dialog in this setup. On hardware, pkgp points the GE framebuffer at the
currently displayed VRAM buffer before opening the OSK so firmware PPGe draws
land on top of pkgp's software framebuffer.

PPSSPP cannot validate the final ISO mount step yet: when
`sctrlKernelLoadExecVSHWithApitype` is called from a homebrew (rather than from
VSH), PPSSPP 2.0 routes the passed image path to `sceKernelLoadExec`, which
tries to parse the ISO as an executable and stops with an HLE failure. The
launch call chain reaches that point; real ISO launch, real `SystemCtrlForUser`
imports, real Wi-Fi/APCTL timing, the native Netconf/OSK PPGe overlays and
background-thread performance still need ARK-4 hardware testing. PPSSPP's HLE HTTP stack implements `sceHttpReadData` by buffering a complete
response and does not deliver bytes incrementally like hardware; the bounded
Range fallback works around its 64 MiB body limit, but fine-grained streaming
progress for a single response is best verified on a real PSP.

## Layout

- `src/lib.rs`, `src/iso9660.rs`, `src/sfo.rs`, `src/gameinfo.rs` — minimal
  ISO 9660 + PSP metadata readers, including PBP `PARAM.SFO` title-ID reading
  for installed EBOOT detection.
- `src/region.rs`, `src/nps.rs`, `src/download.rs` — title-ID region mapping,
  borrowed NoPayStation `PSP_GAMES.tsv` parser, and download paths / safe
  filename stems / canonical icon stems / resume planning.
- `src/png.rs` — bounded PNG decoder and 14×14 box-filtered thumbnail/cache
  format with host tests.
- `src/aes.rs`, `src/lzrc.rs`, `src/pkg.rs`, `src/psar.rs` — PKG AES-CTR/CMAC
  handling, PSP AMCTRL cipher, LZRC decoder, PKG item reader, and streaming
  `EBOOT.PBP`/PSAR → ISO extraction.
- `src/main.rs`, `src/app.rs`, `src/ui.rs`, `src/font.rs`, `src/osk.rs`,
  `src/sysio.rs`, `src/systemctrl.rs`, `src/http.rs`, `src/worker.rs`,
  `src/icons.rs` — PSP entry point, library/search/queue state machine with
  background queue manager, polished framebuffer UI (chips, toasts, empty
  states, sliding highlights, inline progress) with procedural
  background/rounded cards/button glyphs, firmware PGF text renderer with
  downsampled glyph cache and ASCII fallback, native `sceUtilityOsk` keyboard
  wrapper, file I/O wrappers, `SystemCtrlForUser` imports, the PSP HTTP Range
  client with shared network stack, the extractor thread wrapper, and icon
  cache/worker support.
- `tools/make_icon_pack.py` — PC helper that converts PSN store cover art
  into pkgp `.thumb` icon packs (requires Pillow).
- `tests/real_iso.rs` — host integration test using a formatted ISO image.

## Roadmap

- **Priority: real-hardware validation** on ARK-4: `SystemCtrlForUser` import
  ABI, ISO launch path, Wi-Fi/APCTL timing, background queue and extractor
  thread concurrency, shared reference-counted network stack, icon worker
  priority, and Memory Stick throughput.
- Support `https://` NPS links and additional catalog metadata; optionally add
  a built-in online icon-pack update UI.
- More icon polish (larger selected-cover view) and additional CFW variants.
