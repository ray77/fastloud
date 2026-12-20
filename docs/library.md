# Using FastLoud in your own Rust program

The crate `fastloud` normalizes the loudness of audio and video files. Its output is bit-identical to FFmpeg's
`loudnorm` filter, at a multiple of the speed. Video, subtitles, chapters and attachments are copied unchanged.
Everything the command line program does comes from this crate. FFmpeg's libraries do the reading, decoding, encoding
and writing, so a program that uses the crate needs them, installed or [built in](#ffmpeg-inside-your-program).

Contents: [Set up](#set-up) · [Complete example](#complete-example) · [Options](#options) · [Film mode](#film-mode) ·
[Progress](#progress) · [Cancelling, threads, errors](#cancelling-threads-errors) · [Results](#results) ·
[FFmpeg inside your program](#ffmpeg-inside-your-program) · [Windows](#windows) · [Platforms](#platforms) · [Versions](#versions) ·
[Problems](#problems) · [Giving a binary to others](#giving-a-binary-to-others)

## Set up

1. **Install** Rust 1.90 or newer, pkg-config, and FFmpeg 9.x with its libraries and headers. On macOS:

   ```bash
   brew install ffmpeg pkgconf
   ```

   Linux distributions mostly ship an older FFmpeg; there you have to
   [build version 9](#ffmpeg-inside-your-program). On Windows FFmpeg always has to be built, see [Windows](#windows).
   Other FFmpeg versions are refused at build time. Neither bindgen nor libclang is needed.

2. **Add the crate** to `Cargo.toml`. It is not on crates.io; Cargo finds it in the repository by its name:

   ```toml
   [dependencies]
   fastloud = { git = "https://github.com/ray77/fastloud", rev = "<commit>" }   # or: tag = "<release>"

   # Without optimization the audio engine is far too slow, also in debug builds of your program.
   [profile.dev.package."*"]
   opt-level = 3
   ```

   Always pin a release tag or a commit, see [Versions](#versions). A local copy works with
   `path = "../fastloud/crates/fastloud"`.

3. **Build** with `cargo build`. If FFmpeg is not where pkg-config looks, set one of these variables:

   | Variable | When | Meaning |
   |---|---|---|
   | `PKG_CONFIG_PATH` | build | Directory with FFmpeg's `.pc` files, e.g. `/path/to/ffmpeg/lib/pkgconfig` |
   | `FASTLOUD_FFMPEG_STATIC` | build | Absolute path of a static FFmpeg that goes [into the program](#ffmpeg-inside-your-program) |
   | `LD_LIBRARY_PATH` | run, Linux | Directory of FFmpeg's shared libraries if the system does not know it |

   In `.cargo/config.toml` of your program they also apply when an editor starts the build:

   ```toml
   [env]
   PKG_CONFIG_PATH = "/path/to/ffmpeg/lib/pkgconfig"
   ```

`cargo doc -p fastloud --no-deps --open` in your program shows the documentation of every type and function.

## Complete example

`src/main.rs` of a program with nothing but the dependency above. The work runs on its own thread and reports over a
channel, as a program with a window needs it; pressing Enter cancels.

```rust,no_run
use fastloud::{
    CancelToken, CommonOptions, EncodeOptions, Error, LoudnormParams, PassReport, Phase, Progress,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;

/// What the worker tells the rest of the program.
enum Event {
    Progress(Progress),
    /// The last event, also after an error or cancelling.
    Ended(Result<Vec<PassReport>, Error>),
}

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1).map(PathBuf::from);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!("usage: INPUT OUTPUT");
        return ExitCode::from(2);
    };

    // What to normalize to, and how to run.
    let params = LoudnormParams {
        target_i: -16.0,  // LUFS
        target_tp: -1.5,  // dBTP
        target_lra: 11.0, // LU
        ..Default::default()
    };
    let cancel = CancelToken::new();
    let common = CommonOptions {
        cancel: cancel.clone(),
        ..Default::default()
    };

    // The worker: `normalize` blocks until the output file is complete.
    let (events, window) = mpsc::channel();
    let worker = thread::spawn(move || {
        let progress = events.clone();
        let result = fastloud::normalize(
            &input,
            &output, // the extension selects the container
            &params,
            2, // passes: measure, then normalize
            &EncodeOptions::default(), // same codec, bit rate and sample rate as the source
            &common,
            Some(&move |p: &Progress| {
                let _ = progress.send(Event::Progress(*p));
            }),
        );
        let _ = events.send(Event::Ended(result));
    });

    // The "Cancel" button.
    thread::spawn(move || {
        if std::io::stdin().read_line(&mut String::new()).is_ok_and(|n| n > 0) {
            cancel.cancel();
        }
    });

    // The event loop. With a window: empty the channel with `try_recv` once per frame.
    let mut result = None;
    for event in window {
        match event {
            Event::Progress(p) => {
                let what = match p.phase {
                    Phase::Done => "done",
                    _ if p.pass < p.passes => "measuring",
                    _ => "normalizing",
                };
                println!("{:5.1} % {what}", 100.0 * p.fraction);
            }
            Event::Ended(r) => result = Some(r),
        }
    }
    worker.join().expect("the worker panicked");

    match result.expect("the worker always sends its result") {
        Ok(reports) => {
            for s in &reports.last().expect("one report per pass").streams {
                let v = s.stats.values();
                println!("track {}: {} -> {} LUFS", s.audio_index, v.input_i, v.output_i);
            }
            ExitCode::SUCCESS
        }
        Err(Error::Cancelled) => {
            println!("cancelled, no output written");
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("failed: {e}");
            ExitCode::FAILURE
        }
    }
}
```

Besides `normalize` there are `normalize_film`, the [film mode](#film-mode), `analyze`, which only measures, and
`probe::probe`, which lists the streams of a file.

## Options

Fields that are left out get their default through `..Default::default()`. Always write it: later versions add fields.

| `LoudnormParams` | Default | Meaning |
|---|---|---|
| `target_i` | -24 | Loudness to reach, LUFS (-70 to -5) |
| `target_tp` | -2 | Highest true peak, dBTP (-9 to 0) |
| `target_lra` | 7 | Loudness range to reach, LU (1 to 50) |
| `linear` | `true` | Use one constant gain if the targets allow it, otherwise change the gain over time |
| `dual_mono` | `false` | Measure mono as if it came from two speakers |
| `measured`, `offset` | `None` | Values of an earlier analysis; `normalize` with 2 passes does this itself |

| `EncodeOptions` | Default | Meaning |
|---|---|---|
| `codec` | as the source | Name of an FFmpeg encoder: `aac`, `ac3`, `eac3`, `flac`, `libopus`, ... Where FFmpeg has no stable encoder for the source's codec (TrueHD, DTS), AC3 at 640 kbit/s |
| `bit_rate` | as the source | bit/s |
| `sample_rate` | as the source | Hz |
| `format` | from the extension | FFmpeg's name of the container |
| `add_track` | `None` | Keep the original audio and add the normalized track with this title after all other streams |

| `CommonOptions` | Default | Meaning |
|---|---|---|
| `backend` | `Native` | `Native` is FastLoud's own engine. `Reference` is FFmpeg's own loudnorm with the same result, many times slower, to compare with. `Backend::auto()` is the fastest one on the computer at hand, so far always `Native` |
| `audio` | all | Which audio tracks: `AudioSelection::All`, `Indices(vec![0])`, or `Tracks` by language |
| `tracks` | `Sequential` | Several tracks one after the other, or `Parallel` |
| `cancel` | new token | Keep a clone to stop the run |
| `hash_pcm`, `dump_pcm` | off | For tests: hash or file of the audio before encoding |

## Film mode

loudnorm was made for streams and programmes. With films it turns the gain up in a quiet scene and has to take it back
when the next one is loud, which can be heard. `normalize_film` works differently: one gain for the whole film brings the
dialogue to a target; on top of it loud scenes are turned down and quiet ones lifted a little, slowly and
ahead of time. A true peak limiter catches the rest. There is no FFmpeg filter it could be compared with.

```rust,ignore
let params = fastloud::FilmParams::default();
let reports = fastloud::normalize_film(&input, &output, &params, &encode, &common, Some(&progress))?;
```

It takes the same `EncodeOptions`, `CommonOptions` and callback as `normalize`, reports two passes, and cancels in the
same way.

| `FilmParams` | Default | Meaning |
|---|---|---|
| `dialogue` | -19 | Loudness of the dialogue, LUFS (-40 to -10). The default is about as loud as loudnorm with `target_i: -16.0` |
| `true_peak` | -2 | Highest true peak, dBTP (-9 to 0) |
| `lift` | 6 | How much quiet scenes are lifted at most, dB (0 to 20); 0 = not at all |

What it did with a track is in `StreamResult::film` (`None` after `normalize`): the dialogue loudness it found and where it
found it, the gain, the largest lift and cut, and in the report of the second pass how much the limiter did.
`stats` has the loudness before and after as usual; after the first pass the values of the output are a forecast.

## Progress

The callback gets a `Progress` at most every 200 ms and once at the end of every run (one pass over one track).

| Field | Meaning |
|---|---|
| `fraction` | 0 to 1 over all passes and tracks: **the value for a progress bar**. Never goes back; is 1 only when the output file is complete |
| `phase` | `Processing`; `Finishing`: the input is read, the rest is being worked off; `Done`: the last report |
| `pass`, `passes` | Current pass from 1, and how many there are |
| `track`, `tracks` | Current track from 1, and how many are processed one after the other |
| `position`, `duration` | What has been read in this run, and the length of the file, in seconds. `position` is ahead of the result. `duration` can be unknown; `fraction` then only moves from run to run |
| `elapsed` | Seconds since this run began, not since the call |

Remaining time: `seconds_since_the_call * (1.0 - fraction) / fraction`.

## Cancelling, threads, errors

* **Threads:** `normalize` and `analyze` block, so call them on a thread of your own. They start their workers
  themselves (about 4 busy cores) and have ended all of them when they return. Several calls at the same
  time are allowed, but cost more CPU time than they save in wall time.
* **Callback:** it runs on the thread that called `normalize`, and the work waits for it. Pass the report on and
  return. It cannot borrow local variables; move clones into it.
* **Cancelling:** `cancel()` on any clone of the token, from any thread. The call returns `Error::Cancelled`, normally
  within 0.1 s. A token stays cancelled, so make a new one for every run. A read that hangs, e.g. on a network
  drive that does not answer, cannot be interrupted. The library installs no signal handlers: if Ctrl-C is to
  cancel, your program has to call `cancel()` itself.
* **Files:** the output gets its name only when it is complete. After an error or cancelling, no temporary file is
  left and a file that was there before is unchanged. If the process is killed, hidden files
  (`.NAME.fastloud-part…`) can stay next to the output. `normalize` replaces an existing
  output **without asking**, but never its own input.
* **Errors:** the text of `fastloud::Error` is meant for people.

  | Variant | Meaning |
  |---|---|
  | `Cancelled` | Cancelled with the token |
  | `Invalid` | Input or options do not work: value out of range, no audio track, codec that does not fit the container |
  | `Av` | FFmpeg reported an error, e.g. file not found or not a media file; with FFmpeg's code |
  | `Io` | Reading or writing failed |
  | others | Not expected; please report them |

* **Messages:** notes and warnings go to the [`log`](https://docs.rs/log) crate; install a logger to see them. FFmpeg
  itself writes to stderr; `fastloud::set_av_log_level(16)` limits that to errors.

## Results

`normalize` returns one `PassReport` per pass, the last one for the normalization. It has the duration (`seconds`)
and one `StreamResult` per track in `streams`, with the loudness before and after in `stats`: the text FFmpeg prints in
`stats.input_i`, `stats.output_i` and so on, or as numbers with `stats.values()` (silence gives `-inf`).
`stats.is_linear()` tells whether one constant gain was enough. All reports and `Progress` implement `serde::Serialize`.

## FFmpeg inside your program

By default your program loads FFmpeg's shared libraries from where they were when you built it, e.g. from
Homebrew's folder. To run without an installed FFmpeg, it has to contain a static one. The repository has a script
for it, which needs a C compiler, make, pkg-config and opus (macOS: `xcode-select --install`,
`brew install opus pkgconf`). Cargo does not download FFmpeg's source, so use a clone of your own:

```bash
git clone https://github.com/ray77/fastloud && cd fastloud
git submodule update --init --checkout --depth 1 third_party/FFmpeg
STATIC=1 scripts/build-ffmpeg.sh
```

After a few minutes the libraries are in `work/ffmpeg/n9.0.2-static` of the clone. Copy the folder anywhere
you like and name it in `.cargo/config.toml` of your program:

```toml
[env]
FASTLOUD_FFMPEG_STATIC = "/path/to/n9.0.2-static"
```

Nothing else changes. `otool -L target/release/your-program` then shows only `/usr/lib` and `/System`.

* **MP3:** this FFmpeg has no MP3 encoder (LAME), so an MP3 track is written as AC3 at 640 kbit/s unless you set
  another `codec`. All other output is the same as with the shared libraries.
* **Oldest macOS:** FFmpeg is built for macOS 11, but Homebrew's `libopus.a` for the macOS it is installed on. The linker
  warns "was built for newer 'macOS' version", and the program is only safe to use from that version on. For older
  systems build opus yourself with `MACOSX_DEPLOYMENT_TARGET=11.0` and pass its prefix to the script as `OPUS_PREFIX`.
* **Shared FFmpeg 9.0.2:** the same script without `STATIC=1` installs shared libraries to `work/ffmpeg/n9.0.2`; use them with
  `PKG_CONFIG_PATH`.

## Windows

The toolchain is Rust's normal one, MSVC, with FFmpeg [inside the program](#ffmpeg-inside-your-program): static
libraries of FFmpeg 9.0.2, made with `cl.exe`, with zlib, bzip2 and opus, without GPL parts. The finished program
needs no DLLs other than those of Windows and the Visual C++ runtime (`vcruntime140.dll`), like every Rust program
built with MSVC. Programs that use the crate need neither pkg-config nor LLVM.

**FFmpeg, once.** Needed for this: Visual Studio or its Build Tools with the C++ workload,
[MSYS2](https://www.msys2.org) with `pacman -S make diffutils nasm pkgconf`, and [vcpkg](https://vcpkg.io) with
`vcpkg install zlib bzip2 opus --triplet x64-windows-static-md`. Clone without converting line ends, which FFmpeg's
`configure` does not survive:

```bat
git clone -c core.autocrlf=false https://github.com/ray77/fastloud.git
cd fastloud
git submodule update --init --checkout --depth 1 third_party/FFmpeg
```

Then, in the same folder, but in the "x64 Native Tools Command Prompt" of Visual Studio:

```bat
set STATIC=1
set MSYS2_PATH_TYPE=inherit
set CHERE_INVOKING=1
set DEPS_PREFIX=C:\vcpkg\installed\x64-windows-static-md
C:\msys64\usr\bin\bash.exe -lc scripts/build-ffmpeg.sh
```

**Your program.** Name the result in its `.cargo/config.toml`, with slashes; everything else is as on the other platforms:

```toml
[env]
FASTLOUD_FFMPEG_STATIC = "C:/path/to/n9.0.2-static"
```

The libraries are built for the C runtime as a DLL (`/MD`), Rust's default. A program built with
`-C target-feature=+crt-static` needs them built with `/MT`, which has not been tried.

**Files:**

* **Names:** every Unicode name that is valid UTF-16 works, and so do paths of more than 260 characters.
* **Replacing an output:** Windows refuses to replace a file that another program, such as a player, holds open.
  `normalize` checks this before it starts and returns an error at once. If the file is opened during the run, it tries
  for about a second at the end; then it fails and the old file stays.
* **Temporary files** (`.NAME.fastloud-part…`) are visible on Windows.
* **Input as output** is recognized by volume and file number, so through hard links, symbolic links and different
  spelling, too. On file systems without file numbers (FAT, exFAT) the resolved paths are compared.

**What was checked:**

| Where | What |
|---|---|
| Windows Server 2025, x86_64 with AVX2 and FMA3, by CI with every change | FFmpeg and FastLoud build with MSVC; the tests, including Unicode names, long paths and replacing files; 147 synthetic runs with each backend, none of them different from the `ffmpeg` program of the same build; the example above as a program of its own, with nothing but `System32` on the `PATH` |
| Cross-built on macOS only | Rust's GNU toolchain (`x86_64-pc-windows-gnu`) with FFmpeg made by mingw-w64: everything compiles and links |
| Not checked | Windows 10 and 11, films of full length, network drives, FAT and exFAT |

## Platforms

| Platform | State |
|---|---|
| macOS, Apple silicon | Supported; bit-identical to FFmpeg 9.0.2, checked with every change. With shared and with static FFmpeg |
| Linux x86_64 | Supported; bit-identical to FFmpeg 9.0.2 built with clang on the same CPU, checked by CI with a shared FFmpeg. Static FFmpeg not tried |
| macOS on Intel, Linux arm64 | Not tested |
| Windows x86_64 | Supported with static FFmpeg and Rust's MSVC toolchain; bit-identical to FFmpeg 9.0.2 built with MSVC on the same CPU, checked by CI. See [Windows](#windows) |
| Windows on ARM | Not supported |
| 32-bit systems | Not supported |

The bindings are made from FFmpeg 9.0.2 and fit all 9.x releases, because FFmpeg keeps its interface within a major
version. That the output is bit-identical has only been checked with 9.0.2.

Files normalized on different kinds of CPU (ARM and x86_64, or x86_64 with and without AVX/FMA3) can differ in the last
bits, because FFmpeg itself computes differently there. On each of them FastLoud does what FFmpeg does.

## Versions

Before 1.0 a new minor version (0.1 → 0.2) may change the interface, a patch version does not. Two things can come
with any version and do not count as a change: new fields in the options (hence `..Default::default()`), and new fields and
variants in what FastLoud returns. Those types are `#[non_exhaustive]`, so a `match` on `Error` or `Phase` needs a `_` arm.
What `cargo doc` does not show is internal.

## Problems

| Message | Cause |
|---|---|
| `FastLoud needs FFmpeg 9.x (…)` while building | pkg-config finds no FFmpeg, or another version. Check with `pkg-config --modversion libavcodec` (needed: 63.x) |
| `FASTLOUD_FFMPEG_STATIC: … does not exist` | The path is not absolute, or not a static build |
| `cannot replace …` (Windows) | The file is read-only, or another program, e.g. a player, has it open |
| `Library not loaded` (macOS), `cannot open shared object file` (Linux) when starting | The shared libraries are no longer where they were; build again, use `LD_LIBRARY_PATH`, or put FFmpeg inside |
| Very slow | Debug build without `opt-level`, or `backend` set to `Reference` |

## Giving a binary to others

Facts to check, not legal advice. FastLoud and FFmpeg are under the LGPL 2.1 or later. Building and using your program
yourself requires nothing. Once you give someone a binary that contains them:

* Include a notice that both are used, the licence text (`LICENSE`), and the notices of opus (its `COPYING`), libebur128 (head of
  FFmpeg's `libavfilter/ebur128.c`), the Independent JPEG Group (FFmpeg's `LICENSE.md`) and the Rust crates. On Windows
  also those of zlib and bzip2, which are in the program there; macOS has its own.
* Offer the matching source: FastLoud at that commit, FFmpeg 9.0.2 and `scripts/build-ffmpeg.sh`.
* Recipients must be able to replace the LGPL parts with modified ones. With the source of the whole program they
  can. A closed-source program has to meet section 6 of the LGPL; running the program `fastloud` separately
  (`--progress json`) is the simplest way there.
* Ship an LGPL build of FFmpeg, such as the static one above. Homebrew's is under the GPL 3
  (`fastloud::ffmpeg_license()` tells).
* The binary contains paths of the machine it was built on, including the user name: `strings -a your-program | grep /Users/`.
