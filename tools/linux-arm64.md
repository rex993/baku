# Linux ARM64

Experimental native source build, tested on NVIDIA GB10 with Clang and LLD 18.
There is no Linux ARM64 release archive. Use a native AArch64 Rust toolchain,
Git with Git LFS, CMake, Ninja, Clang, LLD (`ld.lld` on PATH), curl, tar and xz.
For GPU rendering, install an NVIDIA driver with Vulkan and OptiX support.

From the Baku checkout, use a fresh source directory and a dedicated install
directory. Enable Git LFS before Blender is cloned so its startup files and
precompiled libraries are checked out.

```bash
git lfs install --skip-repo
export BLENDER_SRC_ROOT="$HOME/src/baku-arm64"
export PORTABLE_BLENDER_DIR="$BLENDER_SRC_ROOT/blender-official"
export BAKU_LIB_DIR="$HOME/opt/baku-arm64/lib"
tools/fetch-cycles-kernels.sh "$PORTABLE_BLENDER_DIR"
CC=clang CXX=clang++ JOBS=10 tools/build-blender.sh
cargo build --locked --release -p ba-cli -p ba-daemon
target/release/ba --version
```

The build selects Blender's `lib-linux_arm64` dependencies and applies a
one-line fix for Clang's parsing of a dependent template in Blender 5.3.0.
Use a fresh Blender checkout when the Baku ABI patch changes.

The kernel fetch verifies the official Linux x64 archive and extracts only
Cycles GPU kernels. No x86 executable or host library is used. To check
OptiX through MCP, run `target/release/ba mcp`, open a session and call
`session_ping` with `init_gpu=true`. Check for `OPTIX` in `gpu.cycles_device`
and confirm a Cycles GPU render reports `device=OPTIX`.
