# pkgp

A pkgj-style game launcher for the Sony PSP, written in Rust with
[`rust-psp`](https://github.com/overdrivenpotato/rust-psp).

pkgp combines plain ISO 9660 images already on the Memory Stick (or PSP Go
internal storage) with entries from a NoPayStation `PSP_GAMES.tsv` index. NPS
entries can be downloaded over HTTP, decrypted and repackaged on-device into
`ISO/<title-id>.iso`, then launched immediately. Local images are launched
through the custom firmware's `SystemCtrlForUser` API, using the same launch
sequence as ARK-4's `arkMenu`.

The platform-independent core includes PSP PKG/PSAR decryption:
AES-128/CTR/CMAC, the PSP AMCTRL block cipher, LZRC decompression, PKG header
and item-table parsing, and streaming `USRDIR/CONTENT/EBOOT.PBP` PSAR → ISO
extraction. The PSP binary adds the NPS index browser, resumable HTTP Range
downloads, progress/cancel screens and on-device repackaging.

## Building

Requirements:

- A Rust nightly toolchain with the `rust-src` component (`rust-toolchain.toml`
  pins `nightly`).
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

## Usage

### Interface

The library screen uses an animated XMB-inspired blue wave background with
drifting light motes, a compact top bar (logo, ISO/NPS counts), a translucent
list card, colored region badges (local ISOs vs NPS entries), a sliding
gradient selection bar with a moving sheen, a scrollbar, and a footer showing
the selected title's details plus colored PSP button glyphs. Progress,
launching and error screens use centered translucent cards over the same
background.

Rendering is double-buffered in EDRAM: every frame is drawn into an off-screen
VRAM buffer and flipped at vblank, so selection changes and animations do not
tear or blink. The list redraws continuously for the animated wallpaper and
sliding highlight, while non-list states only redraw on changes (progress cards
redraw on their throttled callback).

Put `.iso` images in `ms0:/ISO` (or `ef0:/ISO`); subdirectories are scanned up
to four levels deep. Start **pkgp** from the PSP's Game menu.

### NPS index and downloads

Place a NoPayStation `PSP_GAMES.tsv` index at:

```text
ms0:/PSP/GAME/pkgp/PSP_GAMES.tsv
```

On a PSP Go, `ef0:/PSP/GAME/pkgp/PSP_GAMES.tsv` is also searched. Entries with
a plain `http://` download link and a non-zero size are shown alongside local
images. Unavailable catalog rows (`MISSING`, `CART ONLY`, or blank sizes) are
skipped. Older PKG layouts without an item-table metadata entry default to
offset 0. An NPS entry is hidden when `ms0:/ISO/<title-id>.iso` or
`ef0:/ISO/<title-id>.iso` already exists. The combined list is sorted by
display name.

A full NoPayStation `PSP_GAMES.tsv` has thousands of games. To stay within the
PSP's kernel object limit — `rust-psp`'s default allocator consumes a kernel
memory object per Rust allocation — the parser borrows fields from the TSV and
the PSP library keeps all displayed strings in one compact arena.

Text uses the PSP firmware's built-in PGF font library (`sceLibFont`),
selecting the Japanese font (`jpn0.pgf`) so Latin, kana and kanji names render
properly. Glyphs are rasterized once through `sceFontGetCharGlyphImage` into a
small BMP-indexed alpha cache and blended into the framebuffer. If libfont or
the firmware font is unavailable, pkgp falls back to its bundled 8×8 ASCII
bitmap font (with non-ASCII characters shown as `?`).

The list shows 10 rows at the firmware font's native 18–20 px size rather than
the earlier 22 tiny rows; this keeps Japanese glyphs readable.

Selecting an NPS entry with Cross downloads and extracts it using:

- Partial package: `<device>:/PSP/GAME/pkgp/cache/<title-id>.pkg.part`
- Temporary ISO: `<device>:/ISO/<title-id>.iso.part`
- Final ISO: `<device>:/ISO/<title-id>.iso`

Downloads resume automatically when a partial file is present: pkgp sends an
HTTP `Range: bytes=<offset>-` request and appends when the server replies
`206 Partial Content`. If a server ignores Range and replies `200`, pkgp starts
the file over from byte zero. Downloaded size is checked against the catalog
entry. Cancelling or hitting a network error keeps the partial package for a
future resume. A corrupt or non-resumable extraction error removes the bad
partial package. After a successful extraction the temporary ISO is renamed
into place, the partial package is deleted, the library is reloaded and the
new ISO is launched automatically.

Wi-Fi uses the PSP's saved network connection through `sceNetApctl`. Only
`http://` NPS links are supported at present.

### Controls

| Button | Action |
| --- | --- |
| D-Pad Up / Down | Move selection |
| D-Pad Left / Right | Move one page |
| Cross (X) | Launch local image, or download / extract selected NPS entry and launch it |
| Circle | Cancel an active download or extraction |
| Triangle | Rescan local ISOs and the NPS index |
| Home | Exit (registered exit callback) |

On the list: an NPS entry has an `NPS` badge and now says `Download` in the footer; a local ISO says `Launch`.

On a launch failure or download/extraction problem screen, pressing Cross,
Circle, Triangle or Start returns to the list. The error screen shows the
failure message and game name; a local launch failure shows the error code in
hex. D-pad directions repeat while held (after a short initial delay). In
PPSSPP's default keyboard layout, PSP Cross is **Z** and Circle is **X**; the
`X` in the footer denotes the PSP Cross button glyph, not the keyboard X key.

For uncompressed ISO images, pkgp reads the title and title ID from the
image's `PARAM.SFO` and volume descriptor, shows the region derived from the
title ID, and detects `EBOOT.OLD`. Files without readable metadata fall back to
their filename. Other image extensions recognised by ARK-4 (`img`, `cso`,
`zso`, `jso`, `dax`) are listed by filename and passed to the UMD driver.

### Progress screens

- `Connecting...` shows the selected game and byte counts once the transfer
  begins.
- `Downloading...` shows bytes received / total, percentage and a progress bar.
- `Extracting ISO...` shows bytes written to the temporary ISO.
- Circle cancels during download or extraction.

Progress redraws are throttled while transferring/extracting. The release build
is strongly recommended: in PPSSPP's software renderer, debug-build drawing is
slow enough to show visible partial frames/tearing.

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

- Combined local ISO + NPS list, headers/counts, selection and footer details.
- Full NPS download, PKG → ISO repackaging (byte-identical to the expected
  ISO), partial cleanup and auto-launch attempt.
- Resuming from a pre-seeded partial with `Range: bytes=<offset>-` and HTTP
  `206`, plus restart when a server ignores Range and replies `200`.
- Download/extraction cancellation, partial preservation and resume, including
  a 128 MB extracted-ISO fixture to observe extraction progress.
- HTTP error screen (404) and returning to the list; unknown-metadata fallback
  for an image without a readable `PARAM.SFO`.
- The live NoPayStation `PSP_GAMES.tsv` (2,463 lines, ~650 KB; 1,821
  downloadable entries shown after filtering unavailable rows): loading,
  sorting, paging to the bottom and Triangle rescan with selection preserved.
  Japanese names render through the PSP firmware `jpn0.pgf` font in PPSSPP;
  real-PSP libfont callbacks still need hardware validation.
- A real free demo from that catalog (`NPHG00061`, 14.8 MB) downloaded from
  Sony's CDN, unpacked to a 132,874,240-byte ISO whose SHA-256 matches
  reference `pkg2zip`. Older demo PKGs omit metadata entry 13; their item
  table defaults to offset 0. PBP-only demos (such as `NPHG00005`) contain no
  `NPUMDIMG` PSAR and cannot be repackaged into an ISO.

PPSSPP cannot validate the final ISO mount step yet: when
`sctrlKernelLoadExecVSHWithApitype` is called from a homebrew (rather than from
VSH), PPSSPP 2.0 routes the passed image path to `sceKernelLoadExec`, which
tries to parse the ISO as an executable and stops with an HLE failure. The
launch call chain reaches that point; real ISO launch, real `SystemCtrlForUser`
imports and real Wi-Fi/APCTL timing still need ARK-4 hardware testing. PPSSPP's
HLE HTTP stack may not deliver response data incrementally in the same way as
hardware, so fine-grained streaming progress during the network phase is best
verified on a real PSP.

## Layout

- `src/lib.rs`, `src/iso9660.rs`, `src/sfo.rs`, `src/gameinfo.rs` — minimal
  ISO 9660 + PSP metadata readers.
- `src/region.rs`, `src/nps.rs`, `src/download.rs` — title-ID region mapping,
  borrowed NoPayStation `PSP_GAMES.tsv` parser, and download paths / safe
  filename stems / resume planning.
- `src/aes.rs`, `src/lzrc.rs`, `src/pkg.rs`, `src/psar.rs` — PKG AES-CTR/CMAC
  handling, PSP AMCTRL cipher, LZRC decoder, PKG item reader, and streaming
  `EBOOT.PBP`/PSAR → ISO extraction.
- `src/main.rs`, `src/app.rs`, `src/ui.rs`, `src/font.rs`, `src/sysio.rs`,
  `src/systemctrl.rs`, `src/http.rs` — PSP entry point, launcher state machine,
  framebuffer UI with procedural background/rounded cards/button glyphs,
  firmware PGF text renderer with glyph cache and ASCII fallback, file I/O
  wrappers, `SystemCtrlForUser` imports and the PSP HTTP Range client.
- `tests/real_iso.rs` — host integration test using a formatted ISO image.

## Roadmap

- Add cover art and richer UI.
- Support `https://` NPS links and additional catalog metadata.
- Verify imports, ISO mount/launch, Wi-Fi and performance on ARK-4 and other
  CFW variants on real hardware.
