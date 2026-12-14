#!/usr/bin/env bash
# Reproducible build recipe for the Baku library (Blender 5.3.0 library + C ABI shim):
# libbaku.so on Linux, libbaku.dylib on macOS.
#
# Builds stock Blender v5.3.0 (commit 02f0899d78e3) as a shared library with:
# - WITH_BAKU_LIB=ON (exports ba_* C ABI symbols)
# - WITH_PYTHON=ON (embedded Python enabled as an agent capability for python.* & addon.*)
# - USD, Alembic, OpenVDB, OpenSubdiv, OIDN, MaterialX, Fluid/Bullet/Jolt all ON.
# - WITH_HEADLESS=ON (no windowing system, no audio; GHOST's headless system gives the offscreen
#   GPU context, so Blender initialises on any thread and outside a GUI session)
# - WITH_CODEC_FFMPEG=ON, WITH_AUDASPACE=ON, WITH_CODEC_SNDFILE=ON (movie files with their sound, as
#   stock: the headless preset turns them off; the precompiled libs are static, so nothing is
#   installed beside the library). No audio device: sound is only mixed down into movies.
# Linux: EEVEE on Vulkan, Cycles CUDA + OptiX. macOS: EEVEE and Cycles on Metal.
#
# Measured clean build time on 32-core Linux (28 Ninja jobs + ld.lld): ~6m 27s.
#
# Overrides: BLENDER_DIR (source tree, e.g. a git worktree), BLENDER_BUILD_DIR, BLENDER_LIBDIR
# (precompiled libs, to share one checkout between trees), CCACHE (compiler launcher),
# BAKU_PATCH (the patch file the source tree carries, default patches/blender-5.3-ba-lib.patch: applied
# when the tree lacks the shim, and its sha256 built into the library, which ba_lib_patch() reports),
# BLENDER_CONFIGURE_ONLY=1 (stop after cmake).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
SRC_ROOT="${BLENDER_SRC_ROOT:-$HOME/src}"
BLENDER_DIR="${BLENDER_DIR:-${SRC_ROOT}/blender}"
OPTIX_DIR="${SRC_ROOT}/optix-dev"
BUILD_DIR="${BLENDER_BUILD_DIR:-${SRC_ROOT}/build-baku}"
INSTALL_DIR="${BAKU_LIB_DIR:-$HOME/opt/baku/lib}"
PORTABLE_BLENDER="${PORTABLE_BLENDER_DIR:-$HOME/opt/blender}"
JOBS="${JOBS:-28}"
PATCH_FILE="${BAKU_PATCH:-${REPO_ROOT}/patches/blender-5.3-ba-lib.patch}"
BLENDER_TAG="v5.3.0"
BLENDER_COMMIT="02f0899d78e374b63e7181d9061e1f7ab03419cc"
OPTIX_TAG="v8.1.0"
OPTIX_COMMIT="50021ea0af6d41609a97777ceebbdf1e1d34efe7"

PLATFORM_LIBS="$(bash "${REPO_ROOT}/tools/blender-platform.sh")"
case "$PLATFORM_LIBS" in
  macos_arm64)
    # One SDK for the compiler's default sysroot (which xcrun matches to the running OS, possibly
    # the Command Line Tools') and Blender's CMAKE_OSX_SYSROOT (the active developer dir's).
    export SDKROOT="$(xcrun --sdk macosx --show-sdk-path)"
    LIB_FILE="libbaku.dylib"
    PLATFORM_ARGS=(
      -DWITH_METAL_BACKEND=ON
      -DWITH_VULKAN_BACKEND=OFF
      -DWITH_CYCLES_DEVICE_METAL=ON
      -DWITH_CYCLES_DEVICE_CUDA=OFF
      -DWITH_CYCLES_DEVICE_OPTIX=OFF
      -DWITH_CYCLES_DEVICE_HIP=OFF
    )
    ;;
  linux_*)
    LIB_FILE="libbaku.so"
    PLATFORM_ARGS=(
      -DWITH_VULKAN_BACKEND=ON
      -DWITH_OPENGL_BACKEND=OFF
      -DWITH_CYCLES_DEVICE_CUDA=ON
      -DWITH_CYCLES_DEVICE_OPTIX=ON
      -DWITH_CYCLES_CUDA_BINARIES=OFF
      -DWITH_CUDA_DYNLOAD=ON
      -DOPTIX_ROOT_DIR="${OPTIX_DIR}"
      -DWITH_CYCLES_DEVICE_HIP=ON
      -DWITH_CYCLES_HIP_BINARIES=OFF
      -DWITH_CYCLES_DEVICE_HIPRT=OFF
      -DWITH_CYCLES_DEVICE_METAL=OFF
      -DWITH_GHOST_WAYLAND=OFF
      -DWITH_GHOST_X11=OFF
      -DCMAKE_SHARED_LINKER_FLAGS="-fuse-ld=lld"
      -DCMAKE_EXE_LINKER_FLAGS="-fuse-ld=lld"
    )
    ;;
esac
LIBDIR="${BLENDER_LIBDIR:-${BLENDER_DIR}/lib/${PLATFORM_LIBS}}"

export PATH="$HOME/.local/bin:$PATH"
mkdir -p "${SRC_ROOT}"

if [ ! -e "${BLENDER_DIR}/.git" ]; then
  git clone --depth 1 --branch "${BLENDER_TAG}" https://projects.blender.org/blender/blender.git "${BLENDER_DIR}"
fi
ACTUAL_COMMIT="$(git -C "${BLENDER_DIR}" rev-parse HEAD)"
if [ "${ACTUAL_COMMIT}" != "${BLENDER_COMMIT}" ]; then
  echo "WARNING: Blender HEAD is ${ACTUAL_COMMIT}, expected pinned ${BLENDER_COMMIT}" >&2
fi

if [ ! -e "${LIBDIR}/.git" ]; then
  git clone --depth 1 --branch blender-v5.3-release "https://projects.blender.org/blender/lib-${PLATFORM_LIBS}.git" "${LIBDIR}"
fi

EXTRA_ARGS=()
if [ -n "${BLENDER_LIBDIR:-}" ]; then
  EXTRA_ARGS+=("-DLIBDIR=${LIBDIR}")
fi
if [ -n "${CCACHE:-}" ]; then
  EXTRA_ARGS+=("-DCMAKE_C_COMPILER_LAUNCHER=${CCACHE}" "-DCMAKE_CXX_COMPILER_LAUNCHER=${CCACHE}")
fi

if [[ $PLATFORM_LIBS == linux_* ]] && [ ! -d "${OPTIX_DIR}/.git" ]; then
  git clone --depth 1 --branch "${OPTIX_TAG}" https://github.com/NVIDIA/optix-dev.git "${OPTIX_DIR}"
fi
if [[ $PLATFORM_LIBS == linux_* ]] && [ "$(git -C "${OPTIX_DIR}" rev-parse HEAD)" != "${OPTIX_COMMIT}" ]; then
  echo "OptiX ${OPTIX_TAG} in ${OPTIX_DIR} is not the pinned ${OPTIX_COMMIT}" >&2
  exit 1
fi

# Clang 18 needs a dependent template disambiguator in Blender 5.3.0.
# Keep this compiler fix separate from the versioned Baku ABI patch.
if [ "$PLATFORM_LIBS" = linux_arm64 ]; then
  fix="${REPO_ROOT}/patches/blender-5.3-kdtree.patch"
  if ! git -C "$BLENDER_DIR" apply --reverse --check "$fix" 2>/dev/null; then
    git -C "$BLENDER_DIR" apply "$fix"
  fi
fi

# Apply our C ABI shim patch idempotently
[ -f "${PATCH_FILE}" ] || { echo "No patch file ${PATCH_FILE}: set BAKU_PATCH to the patch the source tree carries" >&2; exit 1; }
if [ ! -f "${BLENDER_DIR}/source/creator/ba_shim.h" ]; then
  git -C "${BLENDER_DIR}" apply "${PATCH_FILE}"
fi
if command -v sha256sum > /dev/null; then
  PATCH_SHA256="$(sha256sum "${PATCH_FILE}" | cut -d ' ' -f 1)"
else
  PATCH_SHA256="$(shasum -a 256 "${PATCH_FILE}" | cut -d ' ' -f 1)"
fi

cmake -S "${BLENDER_DIR}" -B "${BUILD_DIR}" -G Ninja \
  -C "${BLENDER_DIR}/build_files/cmake/config/blender_headless.cmake" \
  -DCMAKE_BUILD_TYPE=Release \
  -DCMAKE_INSTALL_PREFIX="${INSTALL_DIR}" \
  -DWITH_INSTALL_PORTABLE=ON \
  -DWITH_BAKU_LIB=ON \
  -DBAKU_LIB_PATCH="${PATCH_SHA256}" \
  -DWITH_HEADLESS=ON \
  -DWITH_CODEC_FFMPEG=ON \
  -DWITH_AUDASPACE=ON \
  -DWITH_CODEC_SNDFILE=ON \
  -DWITH_PYTHON=ON \
  -DWITH_PYTHON_INSTALL=ON \
  -DWITH_CYCLES=ON \
  -DWITH_CYCLES_DEVICE_ONEAPI=OFF \
  -DWITH_XR_OPENXR=OFF \
  -DWITH_SDL=OFF \
  -DWITH_BLENDER_THUMBNAILER=OFF \
  -DWITH_DOC_MANPAGE=OFF \
  "${PLATFORM_ARGS[@]}" \
  ${EXTRA_ARGS[@]+"${EXTRA_ARGS[@]}"}

if [ -n "${BLENDER_CONFIGURE_ONLY:-}" ]; then
  exit 0
fi

ninja -C "${BUILD_DIR}" -j "${JOBS}" install

# Blender's Python interpreter goes: WITH_PYTHON_INSTALL installs it beside the standard library,
# with no option to leave it out, and nothing in Baku runs it (libbaku embeds Python).
rm -rf "${INSTALL_DIR}/5.3/python/bin"

# Bundled Python that nothing in Baku reaches: not imported by Blender's startup, Cycles, glTF
# (with numpy and Draco), FBX or any other kept module, and opened by no boot, render or export
# (traced). The ones a script could still reach through preferences.addon_enable are add-ons.
(
  cd "${INSTALL_DIR}/5.3"
  shopt -s nullglob
  py=python/lib/python3.13
  # The static libpython, twice (two copies): only for linking extensions against it.
  rm -f python/lib/libpython3.*.a "${py}"/config-3.*/libpython3.*.a
  # Packaging and build tools: no pip, setuptools or Cython build runs here.
  rm -rf "${py}"/ensurepip "${py}"/venv "${py}"/site-packages/{pip,setuptools,pkg_resources,_distutils_hack,Cython,pyximport,pyproject_metadata}
  rm -rf "${py}"/site-packages/{pip,setuptools,Cython,pyproject_metadata}-*.{dist,egg}-info "${py}"/site-packages/{cython.py,distutils-precedence.pth}
  # Python bindings of libraries Blender itself uses natively (USD, MaterialX, OpenTimelineIO,
  # OpenVDB, OpenEXR, OpenColorIO): no kept module imports them. OpenImageIO's stay: the UV layout
  # export (io_mesh_uv_layout, enabled) writes PNGs with it.
  rm -rf "${py}"/site-packages/{pxr,MaterialX,opentimelineio,PyOpenColorIO,Imath.py}
  rm -f "${py}"/site-packages/{openvdb,OpenEXR}.*.so
  # Developer tools: docs, formatting and the interactive help's topics.
  rm -rf "${py}"/site-packages/{docutils,autopep8.py,pycodestyle.py} "${py}"/site-packages/{docutils,autopep8,pycodestyle}-*.dist-info "${py}"/pydoc_data
  # Add-ons not enabled at start, for interactive Blender: rigging (rigify), Hydra Storm (built
  # without its Python bindings above), VR (built WITH_XR_OPENXR=OFF), translation and node-editor UI.
  rm -rf scripts/addons_core/{rigify,hydra_storm,viewport_vr_preview,ui_translate,node_wrangler}
)
# Cycles' precompiled CUDA/OptiX and HIP kernels (Linux), from the official Blender 5.3.0 at
# PORTABLE_BLENDER_DIR (tools/fetch-cycles-kernels.sh fetches just them): this build makes none
# (WITH_CYCLES_{CUDA,HIP}_BINARIES=OFF); without them Cycles has no NVIDIA/AMD GPU, so missing ones fail.
if [[ $PLATFORM_LIBS == linux_* ]]; then
  KERNELS="${PORTABLE_BLENDER}/5.3/scripts/addons_core/cycles/lib"
  for pattern in 'kernel_sm_*.cubin.zst' 'kernel_compute_*.ptx.zst' 'kernel_optix*.ptx.zst' 'kernel_gfx*.fatbin.zst'; do
    if ! compgen -G "${KERNELS}/${pattern}" > /dev/null; then
      echo "No Cycles kernels ${pattern} in ${KERNELS}: set PORTABLE_BLENDER_DIR to an official Blender 5.3.0, or run tools/fetch-cycles-kernels.sh <dir> and set it to <dir>" >&2
      exit 1
    fi
  done
  mkdir -p "${INSTALL_DIR}/5.3/scripts/addons_core/cycles/lib"
  cp -f "${KERNELS}"/kernel_sm_*.cubin.zst "${KERNELS}"/kernel_compute_*.ptx.zst "${KERNELS}"/kernel_optix*.ptx.zst "${KERNELS}"/kernel_gfx*.fatbin.zst \
        "${INSTALL_DIR}/5.3/scripts/addons_core/cycles/lib/"
fi

echo "Installed ${LIB_FILE} -> ${INSTALL_DIR}/${LIB_FILE}"
ls -lh "${INSTALL_DIR}/${LIB_FILE}" "${INSTALL_DIR}/include/ba_shim.h"