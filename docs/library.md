# FastLoud as a library: platforms

How to call the crate `fastloud` from a program is described in
[development.md](development.md#using-fastloud-from-a-rust-gui); it is the same on every platform. This page
says what works where, and how to build on Windows.

| Platform | Build | State |
|---|---|---|
| macOS arm64 | FFmpeg shared or [static](development.md#self-contained-build-macos-arm64) | in use; every check of this repository runs there |
| Linux x86_64 | FFmpeg shared | type-checked, CI job defined |
| Windows x86_64, Rust's MSVC toolchain | FFmpeg static | CI job defined, **not run on Windows yet** (see below) |
| Windows x86_64, Rust's GNU toolchain | FFmpeg static | cross-built and linked on macOS, **never run** |

Windows on ARM and 32-bit Windows are not supported.

## Windows

### Building

The normal toolchain of Rust on Windows is MSVC, and so is FFmpeg here: static libraries of the pinned 9.0.2,
made with `cl.exe`, with zlib, bzip2 and libopus, without GPL parts. The finished program needs no FFmpeg and
no other DLLs than Windows and the Visual C++ runtime (`vcruntime140.dll`), like every Rust program built
with MSVC.

Needed for building only:

* Visual Studio or its Build Tools with the C++ workload
* Rust for `x86_64-pc-windows-msvc`
* [MSYS2](https://www.msys2.org) with `pacman -S make diffutils nasm pkgconf`, for FFmpeg's build system
* [vcpkg](https://vcpkg.io) with `vcpkg install zlib bzip2 opus --triplet x64-windows-static-md`
* Python 3, only for the check scripts

Clone without converting line ends, which FFmpeg's `configure` does not survive:

```bat
git clone -c core.autocrlf=false https://github.com/ray77/fastloud.git
cd fastloud
git submodule update --init --checkout --depth 1
```

Then, once, in the "x64 Native Tools Command Prompt" of Visual Studio and in the folder of the repository:

```bat
set STATIC=1
set MSYS2_PATH_TYPE=inherit
set CHERE_INVOKING=1
set DEPS_PREFIX=C:\vcpkg\installed\x64-windows-static-md
C:\msys64\usr\bin\bash.exe -lc scripts/build-ffmpeg.sh
```

After that any shell will do:

```bat
set FASTLOUD_FFMPEG_STATIC=C:\path\to\fastloud\work\ffmpeg\n9.0.2-static
cargo build --release
target\release\fastloud.exe devices
```

`devices` shows the FFmpeg versions and "LGPL version 2.1 or later". pkg-config is only needed for building FFmpeg, not
for building Rust programs with `FASTLOUD_FFMPEG_STATIC`.

### In your own program

A dependency on the crate and the path to the static FFmpeg in `.cargo/config.toml` are enough:

```toml
[env]
FASTLOUD_FFMPEG_STATIC = "C:/path/to/fastloud/work/ffmpeg/n9.0.2-static"
```

The libraries are built for the C runtime as a DLL (`/MD`), Rust's default. A program built with
`-C target-feature=+crt-static` needs them built with `/MT`, which has not been tried.

What a release has to contain is the same as [on macOS](development.md#what-a-release-has-to-contain), plus the
licences of zlib and bzip2, which are part of macOS but linked into the program here.

### Files

* **Names:** every Unicode name works that is valid UTF-16, and so do paths of more than 260 characters.
* **Replacing an output:** the result is written under a hidden-style name (`.name.fastloud-part.ext`; Windows shows it) and
  renamed at the end. Windows refuses that while another program, such as a player, holds the old file open.
  `normalize` checks this before it starts and returns an error at once. If the file is opened during the run, the rename is tried
  for about a second; then `normalize` fails and the old file stays.
* **Input as output:** recognized by volume and file number, so through hard links, symbolic links and
  different spelling, too. On file systems without file numbers (FAT, exFAT) the resolved paths are compared.
* **Upper and lower case:** `fastloud batch` treats output names that differ only in case as the same file.

### Output

FastLoud's output is compared with the `ffmpeg` program of the same build, as on the other platforms (D9, D20). An `ffmpeg.exe` from
elsewhere is built with another compiler and C runtime and may differ in the last bits.

### What was checked

| Check | Where |
|---|---|
| Library, CLI, `pcmdiff`, all tests and an external program compile and link, `clippy` without warnings, GNU toolchain | cross-built on macOS |
| The committed bindings fit: the same for the GNU toolchain, other names for the enum types (`int`) for MSVC | macOS, clang with both targets |
| Static FFmpeg 9.0.2 with zlib and bzip2, licence "LGPL version 2.1 or later" | cross-built on macOS with mingw-w64 |
| Build with MSVC, tests, synthetic suite, external program without FFmpeg on the `PATH` | CI job `Windows x86_64`, **not run yet** |
