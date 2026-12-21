# Cross-compiles vibe-gui for Windows (x86_64-pc-windows-gnu) on Linux.
# Used by the `gui-windows` target in .vibe/run.toml. The Run sandbox builds
# this with the directory as context, then runs cargo as uid 1000 with
# CARGO_HOME=/cache/cargo and CARGO_TARGET_DIR=/cache/target, so everything
# cargo needs is set through ENV here, not $CARGO_HOME/config.toml.

# ---------------------------------------------------------------------------
# Stage 1: gpui's D3D11 shaders. gpui_renderer_d3d11's build.rs needs
# fxc.exe (Windows only) for release builds; elsewhere it takes precompiled
# .cso files from GPUI_SHADERS_DIR. Run fxc from the Windows SDK NuGet
# package under Wine. The shaders only change with the
# gpui_renderer_d3d11 version: keep CRATE_VERSION/CRATE_SHA256 in step with
# Cargo.lock (its `checksum` is the .crate's sha256).
FROM debian:trixie-slim AS shaders
ARG CRATE_VERSION=0.3.0
ARG CRATE_SHA256=45d177a9bb51b2ce8ec40209b89bee463d9571e4cb6844546ee8455512e07447
ARG SDK_VERSION=10.0.28000.3231
ARG SDK_SHA256=bd4d044d4ebde9841fcb89572f803ecf617f13740c433a87a5c1bab6e275fece
RUN apt-get update && apt-get install -y --no-install-recommends \
      wine wine64 curl ca-certificates unzip \
 && rm -rf /var/lib/apt/lists/*
WORKDIR /build
RUN curl -fsSL -o sdk.nupkg \
      "https://api.nuget.org/v3-flatcontainer/microsoft.windows.sdk.cpp/${SDK_VERSION}/microsoft.windows.sdk.cpp.${SDK_VERSION}.nupkg" \
 && echo "${SDK_SHA256}  sdk.nupkg" | sha256sum -c - \
 # fxc.exe loads d3dcompiler_47.dll from its own directory.
 && unzip -j sdk.nupkg "c/bin/${SDK_VERSION%.*}.0/x64/fxc.exe" \
      "c/bin/${SDK_VERSION%.*}.0/x64/d3dcompiler_47.dll" -d fxc \
 && rm sdk.nupkg \
 && curl -fsSL -o d3d11.crate \
      "https://static.crates.io/crates/gpui_renderer_d3d11/gpui_renderer_d3d11-${CRATE_VERSION}.crate" \
 && echo "${CRATE_SHA256}  d3d11.crate" | sha256sum -c - \
 && tar xzf d3d11.crate --strip-components=1 \
      "gpui_renderer_d3d11-${CRATE_VERSION}/src/shaders.hlsl"
COPY compile-shaders.sh /build/
# Quiet, headless Wine: no Mono/Gecko install prompts, no debug spew.
ENV WINEPREFIX=/build/wine WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml="
RUN sh compile-shaders.sh /build/src/shaders.hlsl /build/fxc/fxc.exe /out

# ---------------------------------------------------------------------------
# Stage 2: the build image. trixie, not bookworm: bookworm's mingw-w64 is
# too old for whisper.cpp.
FROM rust:trixie
RUN apt-get update && apt-get install -y --no-install-recommends \
      mingw-w64 cmake clang libclang-dev bzip2 curl python3-pip \
 && rm -rf /var/lib/apt/lists/* \
 # cargo-zigbuild (with zig): the dev build's own vibed for the server,
 # linked against glibc 2.31 like CI's (the server is Ubuntu 20.04).
 && pip3 install --break-system-packages --no-cache-dir cargo-zigbuild \
 # whisper.cpp needs std::thread etc.: the posix-threads mingw flavour.
 && update-alternatives --set x86_64-w64-mingw32-gcc /usr/bin/x86_64-w64-mingw32-gcc-posix \
 && update-alternatives --set x86_64-w64-mingw32-g++ /usr/bin/x86_64-w64-mingw32-g++-posix \
 && rustup target add x86_64-pc-windows-gnu \
 # cargo runs as uid 1000, not root.
 && chmod -R a+rwX /usr/local/rustup /usr/local/cargo
# Link libstdc++ and winpthread statically so the exe needs no mingw DLLs:
# rustc asks for -lstdc++ / -lwinpthread, and the linker prefers the
# import libraries (*.dll.a); this directory, searched first, points those
# names at the static archives.
RUN mkdir -p /opt/xwin/static-shim \
 && ln -s "$(x86_64-w64-mingw32-g++ -print-file-name=libstdc++.a)" /opt/xwin/static-shim/libstdc++.dll.a \
 && ln -s /usr/x86_64-w64-mingw32/lib/libwinpthread.a /opt/xwin/static-shim/libwinpthread.dll.a \
 && ln -s /usr/x86_64-w64-mingw32/lib/libpthread.a /opt/xwin/static-shim/libpthread.dll.a \
 && test -f "$(readlink /opt/xwin/static-shim/libstdc++.dll.a)"
# mingw-toolchain.cmake: the cmake crate's toolchain for the Windows target
# (whisper.cpp); it hooks ggml-libprefix.cmake into ggml's project so its
# libraries are named lib*.a, which rustc's windows-gnu target expects.
COPY mingw-toolchain.cmake ggml-libprefix.cmake /opt/xwin/
COPY --from=shaders /out /opt/xwin/shaders
ENV CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc \
    CMAKE_TOOLCHAIN_FILE_x86_64_pc_windows_gnu=/opt/xwin/mingw-toolchain.cmake \
    CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C target-feature=+crt-static -L native=/opt/xwin/static-shim" \
    GPUI_SHADERS_DIR=/opt/xwin/shaders
