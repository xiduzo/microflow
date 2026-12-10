# ---- Stage 1: compile the Rust -> WASM crates ----
# microflow-core is compiled to wasm four ways (codegen / firmata / runtime / js) and
# emitted into apps/web/src/{sketch/codegen,board,runtime,runtime/function-engine}/generated, which the Vite app imports. wasm-pack
# resolves the whole Cargo workspace, so the full repo is copied in. The wasm-pack
# invocations mirror the project's build:wasm scripts exactly — same CWD, relative
# paths, and `--profile wasm-release` — so --out-dir resolves identically to a local
# build and the image ships the same size-tuned binaries. Keep them in step: this is
# a hand-kept copy of those scripts, and a flag added there must be added here or
# the deployed app quietly differs from every other build. No bun in this stage —
# its installer needs unzip (absent from rust:1); wasm-pack is called directly.
FROM rust:1 AS wasm
WORKDIR /app

# wasm toolchain — above the source COPY so it stays layer-cached across commits.
# wasm-pack is version-pinned: `--profile` (used below) landed after 0.13, and an
# unpinned `cargo install` would silently move this build to whatever is latest.
RUN rustup target add wasm32-unknown-unknown \
 && cargo install wasm-pack --locked --version 0.15.0

# whole workspace: wasm-pack loads every member manifest during resolution
COPY . .

# emits apps/web/src/{sketch/codegen,board,runtime,runtime/function-engine}/generated
WORKDIR /app/apps/web
RUN wasm-pack build ../../crates/microflow-codegen-wasm --profile wasm-release --target web --out-dir ../../apps/web/src/sketch/codegen/generated \
 && wasm-pack build ../../crates/microflow-firmata-wasm --profile wasm-release --target web --out-dir ../../apps/web/src/board/generated \
 && wasm-pack build ../../crates/microflow-runtime-wasm --profile wasm-release --target web --out-dir ../../apps/web/src/runtime/generated \
 && wasm-pack build ../../crates/microflow-js-wasm --profile wasm-release --target web --out-dir ../../apps/web/src/runtime/function-engine/generated

# ---- Stage 2: install JS deps, bundle the Vite app, serve ----
FROM oven/bun:1 AS web
WORKDIR /app

# Copy workspace files so Bun workspaces can resolve packages
COPY bun.lock package.json turbo.json tsconfig.json ./
COPY apps ./apps
COPY packages ./packages

# Install dependencies for the whole monorepo (use lockfile).
# Retried once: buildkit runs this concurrently with the wasm stage's ~450MB
# rust:1 layer pull, and under that I/O contention a single package's tarball
# download/extract can fail and take the whole install with it (seen with
# @img/sharp-libvips-linux-x64, an optional binary this image never even uses —
# it rides in via next, an optional peer of better-auth). By the retry the
# image pull has settled. ponytail: a flat retry; pin the stages apart if this
# ever fails twice.
RUN bun install --frozen-lockfile || bun install --frozen-lockfile

# Reuse the WASM compiled in stage 1 — this image has no Rust toolchain
COPY --from=wasm /app/apps/web/src/sketch/codegen/generated  ./apps/web/src/sketch/codegen/generated
COPY --from=wasm /app/apps/web/src/board/generated  ./apps/web/src/board/generated
COPY --from=wasm /app/apps/web/src/runtime/generated  ./apps/web/src/runtime/generated
COPY --from=wasm /app/apps/web/src/runtime/function-engine/generated  ./apps/web/src/runtime/function-engine/generated

# wasm already built above — run only the Vite bundle. `build:app` (= vite build)
# via `bun run` is the proven pattern that runs vite under the bun runtime.
# `build:compress` then writes a .br and .gz next to every compressible file in
# dist (wasm included), so the server below never compresses per request.
WORKDIR /app/apps/web
RUN bun run build:app && bun run build:compress

ENV NODE_ENV=production
EXPOSE 3001

# Serve dist with the static server (server/serve.ts): precompressed variants
# by Accept-Encoding, immutable caching for /assets/, no-cache for index.html,
# SPA fallback for routes and a 404 for a missing file. Bun is PID 1 (no
# `bun run` wrapper), so the SIGTERM a deploy sends reaches it.
CMD ["bun", "server/serve.ts", "--host", "0.0.0.0", "--port", "3001"]
