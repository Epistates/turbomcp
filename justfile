#!/usr/bin/env -S just --justfile

# TurboMCP - Production Rust MCP Framework
# =========================================
# Professional development workflow automation

# Project configuration
project_name := "TurboMCP"
rust_version := "1.95.0"

# Build flags
release_flags := "--release"
all_features_flags := "--all-features"
workspace_flags := "--workspace"

# Directories
crates_dir := "crates"
target_dir := "target"
coverage_dir := "coverage"

# Coverage. These three are the single source of truth: the `coverage` job in
# .github/workflows/test.yml reads them back with `just --evaluate`, so a local
# run and CI cannot disagree about what is measured or where the floor is.
# Excluded are the things line coverage cannot speak to — `@generated` wire types
# (emitted Default/From/Display impls the conversions never call; proven instead by
# the conformance suite and round-trip tests) and turbomcp-codegen, a build tool.
coverage_ignore := '(tests?/|benches/|examples/|fuzz/|/(v2024_11_05|v2025_03_26|v2025_06_18|v2025_11_25|v2026_07_28)/types\.rs|turbomcp-codegen/)'
coverage_min := "85"
# Every target but the benches. The suite is integration-heavy, so `--lib`
# alone counts almost none of it. Benches are left out because the
# instruction-count bench has no test mode: run as a test, it starts its
# Valgrind runner and fails wherever that isn't installed. They count for
# nothing anyway, since `coverage_ignore` excludes their files.
coverage_targets := "--lib --bins --tests --examples"

# v4 codegen: root of the checked-out MCP schema (override with MCP_SCHEMA_ROOT)
mcp_schema_root := env_var_or_default("MCP_SCHEMA_ROOT", "../reference/modelcontextprotocol/schema")

# The upstream revision the checked-in wire types were generated from. The dated
# schemas are released, but upstream still edits them after the tag (2026-07-28
# gained new descriptions and examples in November), so this pins a commit, not
# the tag. The `drift` job in .github/workflows/test.yml reads this back with
# `just --evaluate` and clones that exact ref, so a local `just codegen` and CI
# cannot disagree about which schema is authoritative. Bump it deliberately when
# adopting a new revision, after checking the code against what changed.
mcp_schema_ref := "024d5255eb4466ba4fab21e044b5ba84d6a79327"

# The OpenTelemetry MCP semantic conventions that turbomcp-telemetry follows,
# pinned like the schema: they are in Development status and change often.
# `just semconv-sync` vendors this commit's models into the conformance test's
# fixtures. Bump it deliberately, after checking the telemetry against what
# changed.
semconv_ref := "f6929856c11c99f2c39fd66456cecc3251ac5f44"

# Set shell for both unix and Windows environments
set shell := ["sh", "-euc"]
set windows-shell := ["sh", "-euc", "--"] # Requires Git to be installed with `sh` in PATH if on Windows

# Version info (computed)
version := `grep '^version' crates/turbomcp/Cargo.toml | head -1 | cut -d '"' -f 2`
git_hash := `git rev-parse --short HEAD 2>/dev/null || echo "unknown"`
git_branch := `git rev-parse --abbrev-ref HEAD 2>/dev/null || echo "unknown"`

# Aliases
alias t := test
alias b := build
alias c := check
alias f := fmt

# Default recipe - show help
default:
  @just --list --unsorted

# =============================================================================
# v4 codegen
# =============================================================================

# Regenerate the v4 per-version wire types from the MCP schema (checked in).
[group: 'v4']
codegen:
  #!/usr/bin/env bash
  set -euo pipefail
  root="{{mcp_schema_root}}"
  echo "Generating v4 protocol types from ${root}"
  cargo run -q -p turbomcp-codegen -- \
    "${root}/2024-11-05/schema.json" \
    crates/turbomcp-protocol/src/v2024_11_05/types.rs "MCP 2024-11-05" \
    crates/turbomcp-protocol/tests/registry/2024-11-05.rs
  cargo run -q -p turbomcp-codegen -- \
    "${root}/2025-03-26/schema.json" \
    crates/turbomcp-protocol/src/v2025_03_26/types.rs "MCP 2025-03-26" \
    crates/turbomcp-protocol/tests/registry/2025-03-26.rs
  cargo run -q -p turbomcp-codegen -- \
    "${root}/2025-06-18/schema.json" \
    crates/turbomcp-protocol/src/v2025_06_18/types.rs "MCP 2025-06-18" \
    crates/turbomcp-protocol/tests/registry/2025-06-18.rs
  cargo run -q -p turbomcp-codegen -- \
    "${root}/2025-11-25/schema.json" \
    crates/turbomcp-protocol/src/v2025_11_25/types.rs "MCP 2025-11-25" \
    crates/turbomcp-protocol/tests/registry/2025-11-25.rs
  cargo run -q -p turbomcp-codegen -- \
    "${root}/2026-07-28/schema.json" \
    crates/turbomcp-protocol/src/v2026_07_28/types.rs "MCP 2026-07-28" \
    crates/turbomcp-protocol/tests/registry/2026-07-28.rs
  cargo fmt -p turbomcp-protocol
  # The schema oracle test (crates/turbomcp-protocol/tests/schema_oracle.rs)
  # validates emitted wire JSON against these exact files, so they are vendored
  # from the same revision the types came from and drift-checked with them.
  fixtures=crates/turbomcp-protocol/tests/fixtures/schema
  rm -rf "${fixtures}"
  for rev in 2024-11-05 2025-03-26 2025-06-18 2025-11-25 2026-07-28; do
    mkdir -p "${fixtures}/${rev}"
    cp "${root}/${rev}/schema.json" "${fixtures}/${rev}/schema.json"
    if [ -d "${root}/${rev}/examples" ]; then
      cp -R "${root}/${rev}/examples" "${fixtures}/${rev}/examples"
    fi
  done
  # A local checkout can carry untracked tool state (`.claude/`, `.DS_Store`);
  # CI's fresh clone never does, so vendoring it would fail the drift check.
  find "${fixtures}" -mindepth 1 -name '.*' -prune -exec rm -rf {} +
  echo "Done. Review the diff before committing."

# Vendor the pinned OpenTelemetry MCP convention models for the telemetry
# conformance test (crates/turbomcp-telemetry/tests/semconv_conformance.rs).
[group: 'v4']
semconv-sync:
  #!/usr/bin/env bash
  set -euo pipefail
  repo=open-telemetry/semantic-conventions-genai
  dir=crates/turbomcp-telemetry/tests/fixtures/semconv/mcp
  mkdir -p "${dir}"
  for f in common metrics registry spans; do
    {
      echo "# model/mcp/${f}.yaml from https://github.com/${repo}"
      echo "# at commit {{semconv_ref}}, unmodified below this header."
      echo "# Copyright The OpenTelemetry Authors. Licensed under the Apache License,"
      echo "# Version 2.0: https://www.apache.org/licenses/LICENSE-2.0"
      echo "# Refresh with \`just semconv-sync\` after bumping \`semconv_ref\` in the justfile."
      curl -fsSL "https://raw.githubusercontent.com/${repo}/{{semconv_ref}}/model/mcp/${f}.yaml"
    } > "${dir}/${f}.yaml.tmp"
    mv "${dir}/${f}.yaml.tmp" "${dir}/${f}.yaml"
  done
  echo "Done. Review the diff, then run: cargo test -p turbomcp-telemetry --all-features --test semconv_conformance"

# `types.rs` is `@generated` and CLAUDE.md says never to hand-edit it, but until
# this recipe existed that was a convention with nothing behind it: an edit to a
# generated file, or a codegen change landed without regenerating, sails through
# every other job. The `drift` CI job runs this against the pinned schema ref.

# Fail if the checked-in wire types no longer match what the generator produces.
[group: 'v4']
codegen-check:
  #!/usr/bin/env bash
  set -euo pipefail
  generated="crates/turbomcp-protocol/src/v2024_11_05/types.rs \
             crates/turbomcp-protocol/src/v2025_03_26/types.rs \
             crates/turbomcp-protocol/src/v2025_06_18/types.rs \
             crates/turbomcp-protocol/src/v2025_11_25/types.rs \
             crates/turbomcp-protocol/src/v2026_07_28/types.rs \
             crates/turbomcp-protocol/tests/registry \
             crates/turbomcp-protocol/tests/fixtures/schema"
  # Skipped rather than failed without the schema, so a contributor who hasn't
  # checked out the sibling repo can still run `just test`. CI always clones it
  # (see the `drift` job), so the check is never skipped where it counts.
  if [ ! -d "{{mcp_schema_root}}" ]; then
    echo "SKIP: no MCP schema at {{mcp_schema_root}}."
    echo "      Clone modelcontextprotocol/modelcontextprotocol at {{mcp_schema_ref}}"
    echo "      and point MCP_SCHEMA_ROOT at its schema/ directory to enable this check."
    exit 0
  fi
  just codegen
  # Work tree against the index, like `git diff`, but also counting untracked
  # files (a fixture the schema gained): the second porcelain column is the
  # work-tree state, and it is blank only when the file matches the index.
  if git status --porcelain -- ${generated} | grep -q '^.[^ ]'; then
    echo >&2
    echo "The checked-in wire types do not match the generator's output." >&2
    echo "Either they were hand-edited, or the codegen/schema moved without a" >&2
    echo "regeneration. Run 'just codegen' and commit the result." >&2
    echo >&2
    git status --short -- ${generated} >&2
    exit 1
  fi
  echo "Wire types match the schema."

# Reconcile the five independent lockfiles with local manifest changes.
[group: 'quality']
refresh-locks:
  #!/usr/bin/env bash
  set -euo pipefail
  for dir in crates/turbomcp-conformance crates/turbomcp-interop fuzz \
             crates/turbomcp/tests/renamed_dependency crates/turbomcp-protocol/tests/arbitrary_precision; do
    echo "Refreshing ${dir}/Cargo.lock"
    (cd "${dir}" && cargo update --workspace)
  done
  echo "Done. Review the diff, then run the suites before committing:"
  echo "  just conformance"
  echo "  just interop"

# Fail on a JSON-RPC error code written as a number instead of a
# `turbomcp_core::codes` constant. The spec has reallocated these once already;
# a literal is where the next reallocation gets missed.
[group: 'quality']
codes-check:
  #!/usr/bin/env bash
  set -euo pipefail
  hits=$(find crates -path '*/target' -prune -o -path '*/src/*' -name '*.rs' -print \
    | grep -v '^crates/turbomcp-core/src/error.rs$' \
    | xargs grep -nE 'code:[[:space:]]*-3[0-9]{4}|[=!]= -3[0-9]{4}|\(-3[0-9]{4},|unwrap_or\(-3[0-9]{4}\)|=> -3[0-9]{4}' || true)
  if [ -n "$hits" ]; then
    echo "error: use a turbomcp_core::codes constant, not a numeric code:" >&2
    echo "$hits" >&2
    exit 1
  fi
  echo "No numeric JSON-RPC codes outside turbomcp_core::codes."

# Fail on a reference to the internal plans (`.strategy/`, gitignored) in
# source: a docs.rs reader can't follow `PLAN §4.10` or `Phase 4`.
[group: 'quality']
plan-refs-check:
  #!/usr/bin/env bash
  set -euo pipefail
  # Tests, examples and benches ship in the crates' packages too.
  hits=$(find crates -path '*/target' -prune -o \( -path '*/src/*' -o -path '*/tests/*' \
      -o -path '*/examples/*' -o -path '*/benches/*' \) -name '*.rs' -print \
    | xargs grep -nE 'PLAN(\.md)?[[:space:]]+(§|D[0-9]|MR-)|round-[0-9]+ [A-Z]|Phase [0-9]+|Bucket-[A-Z]|AUDIT_FINDINGS|\.strategy/' || true)
  if [ -n "$hits" ]; then
    echo "error: source cites the internal plans, which readers can't see:" >&2
    echo "$hits" >&2
    exit 1
  fi
  echo "No internal plan references in source."

# Validate the same six dependency graphs we audit, without modifying them.
[group: 'quality']
lock-check:
  #!/usr/bin/env bash
  set -euo pipefail
  for dir in . crates/turbomcp/tests/renamed_dependency crates/turbomcp-protocol/tests/arbitrary_precision \
             crates/turbomcp-conformance crates/turbomcp-interop fuzz; do
    if ! cargo metadata --locked --manifest-path "$dir/Cargo.toml" --format-version 1 >/dev/null; then
      echo "Cannot resolve $dir/Cargo.lock. For manifest drift refresh the workspace with cargo update --workspace and fixtures with just refresh-locks." >&2
      exit 1
    fi
    echo "$dir/Cargo.lock is in sync."
  done

# Build the excluded crates against this tree without changing their lockfiles.
[group: 'quality']
excluded-check:
  #!/usr/bin/env bash
  set -euo pipefail
  for dir in crates/turbomcp-conformance crates/turbomcp-interop; do
    echo "clippy: ${dir}"
    (cd "${dir}" && cargo clippy --locked --all-targets --quiet -- -D warnings)
  done
  echo "check: fuzz"
  # `cargo fuzz` sets `--cfg fuzzing`, which the crates' fuzz entry points need.
  (cd fuzz && RUSTFLAGS="--cfg fuzzing" cargo check --locked --all-targets --quiet)
  echo "check: crates/turbomcp/tests/renamed_dependency"
  cargo check --locked --quiet --manifest-path crates/turbomcp/tests/renamed_dependency/Cargo.toml
  # Its own workspace, so `arbitrary_precision` stays out of every other build.
  echo "test: crates/turbomcp-protocol/tests/arbitrary_precision"
  cargo clippy --locked --quiet --all-targets --manifest-path crates/turbomcp-protocol/tests/arbitrary_precision/Cargo.toml -- -D warnings
  cargo test --locked --quiet --manifest-path crates/turbomcp-protocol/tests/arbitrary_precision/Cargo.toml
  echo "Excluded crates build with locked dependencies."

# =============================================================================
# Setup
# =============================================================================

# Set up development environment
[group: 'setup']
setup:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Setting up {{project_name}} development environment..."
  rustup toolchain install {{rust_version}}
  rustup default {{rust_version}}
  rustup component add rustfmt clippy llvm-tools-preview
  echo "Development environment ready!"

# Install optional development tools
[group: 'setup']
setup-tools:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Installing optional development tools..."
  echo "Installing core tools..."
  cargo install cargo-watch || echo "Failed to install cargo-watch"
  cargo install cargo-llvm-cov || echo "Failed to install cargo-llvm-cov"
  echo "Installing analysis tools..."
  cargo install cargo-audit || echo "Failed to install cargo-audit"
  cargo install cargo-outdated || echo "Failed to install cargo-outdated"
  cargo install cargo-bloat || echo "Failed to install cargo-bloat"
  echo "Installing performance tools..."
  cargo install cargo-tarpaulin || echo "Failed to install cargo-tarpaulin"
  cargo install flamegraph || echo "Failed to install flamegraph"
  echo "Tool installation completed (some may have failed)"

# Show status of optional development tools
[group: 'setup']
tool-status:
  #!/usr/bin/env bash
  echo "Development Tool Status"
  echo "Core Tools:"
  command -v cargo-watch >/dev/null 2>&1 && echo "  cargo-watch" || echo "  cargo-watch (install: cargo install cargo-watch)"
  command -v cargo-llvm-cov >/dev/null 2>&1 && echo "  cargo-llvm-cov" || echo "  cargo-llvm-cov (install: cargo install cargo-llvm-cov)"
  echo "Analysis Tools:"
  command -v cargo-audit >/dev/null 2>&1 && echo "  cargo-audit" || echo "  cargo-audit (install: cargo install cargo-audit)"
  command -v cargo-outdated >/dev/null 2>&1 && echo "  cargo-outdated" || echo "  cargo-outdated (install: cargo install cargo-outdated)"
  command -v cargo-bloat >/dev/null 2>&1 && echo "  cargo-bloat" || echo "  cargo-bloat (install: cargo install cargo-bloat)"
  echo "Performance Tools:"
  command -v cargo-tarpaulin >/dev/null 2>&1 && echo "  cargo-tarpaulin" || echo "  cargo-tarpaulin (install: cargo install cargo-tarpaulin)"
  command -v cargo-flamegraph >/dev/null 2>&1 && echo "  cargo-flamegraph" || echo "  cargo-flamegraph (install: cargo install flamegraph)"
  echo "System Tools:"
  command -v docker >/dev/null 2>&1 && echo "  docker" || echo "  docker"

# Validate development environment
[group: 'setup']
validate-env:
  #!/usr/bin/env bash
  set -euo pipefail
  echo "Validating development environment..."
  rustup --version >/dev/null 2>&1 || (echo "rustup not found" && exit 1)
  cargo --version >/dev/null 2>&1 || (echo "cargo not found" && exit 1)
  rustc --version | grep -q "{{rust_version}}" || echo "Rust version {{rust_version}} recommended"
  echo "Environment validation completed"

# =============================================================================
# Build
# =============================================================================

# Build all crates in development mode
[group: 'build']
build:
  @echo "Building {{project_name}}..."
  cargo build {{workspace_flags}}
  @echo "Build completed successfully"

# Build optimized release version
[group: 'build']
build-release:
  @echo "Building {{project_name}} release..."
  cargo build {{workspace_flags}} {{release_flags}}
  @echo "Release build completed"

# Build with all features enabled
[group: 'build']
build-all-features:
  @echo "Building {{project_name}} with all features..."
  cargo build {{workspace_flags}} {{all_features_flags}}
  @echo "All features build completed"

# =============================================================================
# Test
# =============================================================================

# Run comprehensive test suite (tests + clippy + fmt)
[group: 'test']
test:
  echo "Running comprehensive test suite..."
  echo "Step 1/9: Running unit, integration, and doc tests (all features)..."
  cargo test --workspace --all-features
  echo "Step 2/9: Running clippy on all crates, targets, and examples..."
  cargo clippy {{workspace_flags}} --all-targets --all-features -- -D warnings
  echo "Step 3/9: Verifying the default-features facade lints, its doc examples compile, it builds without the server, and its features link what they promise..."
  cargo clippy -p turbomcp -- -D warnings
  cargo test -p turbomcp --doc
  cargo test -p turbomcp --no-default-features --features client
  just feature-contract
  echo "Step 4/9: Testing non-default foundation configs (no_std core/protocol, serde_json codec)..."
  cargo test -p turbomcp-core -p turbomcp-protocol --no-default-features
  echo "Step 5/9: Checking formatting on all code (workspace + excluded crates)..."
  cargo fmt --all -- --check
  # `--all` stops at the workspace, and the excluded crates have their own CI
  # jobs that run `cargo fmt -- --check`. Skipping them here meant a gate that
  # passed locally and failed on push, for formatting alone.
  cd crates/turbomcp-conformance && cargo fmt -- --check
  cd crates/turbomcp-interop && cargo fmt -- --check
  cd fuzz && cargo fmt -- --check
  cd crates/turbomcp-protocol/tests/arbitrary_precision && cargo fmt -- --check
  echo "Step 6/9: Verifying wasm portability (no_std foundation, default + no-default)..."
  cargo build -p turbomcp-core -p turbomcp-protocol --target wasm32-unknown-unknown
  cargo build -p turbomcp-core -p turbomcp-protocol --no-default-features --target wasm32-unknown-unknown
  echo "Step 7/9: Building docs the way docs.rs does (nightly, --cfg docsrs), and checking Markdown links..."
  just docs-rs
  just docs-links
  echo "Step 8/9: Checking generated artifacts still match their sources..."
  just lock-check
  just codes-check
  just plan-refs-check
  just codegen-check
  echo "Step 9/9: Building the excluded crates against this tree..."
  just excluded-check
  echo "All tests, linting, and formatting checks passed!"

# Compile standalone consumers and report their normal dependency counts.
[group: 'test']
consumers:
  python3 scripts/check_consumers.py

# Check that the facade's features link what they promise and nothing heavier:
# each knob that exists to leave a dependency out does leave it out. `cargo
# hack` proves the combinations compile; this proves they mean something.
[group: 'test']
feature-contract:
  #!/usr/bin/env bash
  set -euo pipefail
  check_link() {
    local package=$1 expectation=$2 dependency=$3 names
    shift 3
    # Resolve first so an unavailable graph always fails, even for "lacks".
    names=$(cargo tree --locked -q -p "$package" -e normal --prefix none --format '{p}' "$@" | sed 's/ .*//')
    local actual=lacks
    if grep -Fxq "$dependency" <<<"$names"; then actual=has; fi
    if [[ "$actual" != "$expectation" ]]; then
      echo "error: $package $* $actual $dependency (expected $expectation)" >&2
      exit 1
    fi
  }
  has() { check_link turbomcp has "$@"; }
  lacks() { check_link turbomcp lacks "$@"; }
  transport_has() { check_link turbomcp-transport-http has "$@"; }
  transport_lacks() { check_link turbomcp-transport-http lacks "$@"; }
  proxy_has() { check_link turbomcp-proxy has "$@"; }
  proxy_lacks() { check_link turbomcp-proxy lacks "$@"; }

  lacks jsonschema --no-default-features --features client
  has jsonschema --no-default-features --features client,schema-validation
  has jsonschema --no-default-features --features server,schema-validation
  lacks jsonschema --no-default-features --features server
  lacks tonic --features otlp-http
  lacks reqwest --features otlp-grpc
  has tonic --features otlp
  lacks reqwest --features http-server
  lacks reqwest --features websocket-server
  lacks axum --no-default-features --features http-client
  lacks axum --no-default-features --features websocket-client
  lacks reqwest --no-default-features --features websocket-client
  lacks turbomcp-server --no-default-features --features client
  lacks turbomcp-transport-http --no-default-features --features client
  lacks turbomcp-transport-http --no-default-features --features proxy
  lacks reqwest --no-default-features --features proxy
  has reqwest --no-default-features --features proxy,http-client
  lacks axum --no-default-features --features ext-skills-client
  lacks turbomcp-server --no-default-features --features ext-apps-client
  lacks reqwest --no-default-features --features ext-skills
  lacks axum --no-default-features --features ext-events-client
  lacks turbomcp-server --no-default-features --features ext-events-client
  lacks reqwest --no-default-features --features ext-events-client
  lacks axum --no-default-features --features ext-events
  lacks turbomcp-client --no-default-features --features ext-events
  has reqwest --no-default-features --features ext-events

  transport_lacks reqwest --no-default-features --features http-server
  transport_lacks axum --no-default-features --features http-client
  transport_has reqwest --no-default-features --features http-client
  transport_lacks reqwest --no-default-features --features websocket-client
  transport_lacks axum --no-default-features --features websocket-client

  proxy_lacks reqwest --no-default-features
  proxy_has reqwest --no-default-features --features http-client
  proxy_lacks axum --no-default-features --features http-client

  for features in \
    http-client websocket-client http-server websocket-server \
    http websocket client,http client,websocket \
    ext-skills ext-skills-client ext-apps ext-apps-client \
    ext-events ext-events-client proxy; do
    cargo test -q -p turbomcp --no-default-features --features "$features" --test features
  done
  for features in http-server http-client websocket-server websocket-client; do
    cargo check -q -p turbomcp-transport-http --no-default-features --features "$features"
  done
  for features in "" http-client websocket-client; do
    if [ -n "$features" ]; then
      cargo check -q -p turbomcp-proxy --no-default-features --features "$features"
    else
      cargo check -q -p turbomcp-proxy --no-default-features
    fi
  done
  # Compile integration tests with the same roles available to consumers.
  extensions=(-p turbomcp-ext-apps -p turbomcp-ext-skills -p turbomcp-ext-events)
  cargo test --locked -q "${extensions[@]}" --no-default-features
  for role in client server; do
    cargo test --locked -q "${extensions[@]}" --no-default-features --features "$role"
  done
  echo "Feature contract holds."

# Run tests only (no linting/formatting)
[group: 'test']
test-only:
  @echo "Running tests only..."
  cargo test {{workspace_flags}} --lib --tests
  @echo "All tests passed"

# Run tests with all features enabled
[group: 'test']
test-all-features:
  @echo "Running tests with all features..."
  cargo test {{workspace_flags}} {{all_features_flags}} --lib --tests
  @echo "All features tests passed"

# Run unit tests only
[group: 'test']
test-unit:
  @echo "Running unit tests..."
  cargo test {{workspace_flags}} --lib

# Run all integration tests in workspace
[group: 'test']
test-integration-all:
  @echo "Running all integration tests..."
  cargo test {{workspace_flags}} --tests

# Test documentation examples
[group: 'test']
test-docs:
  @echo "Testing documentation examples..."
  cargo test {{workspace_flags}} --all-features --doc
  cargo test -p turbomcp --doc
  cargo test -p turbomcp --doc --no-default-features --features client

# Build and test all examples
[group: 'test']
test-examples:
  @echo "Building examples..."
  cargo build --examples
  @echo "Examples build completed"

# Run both official MCP conformance suites, server and client (needs bun + Node)
[group: 'test']
conformance:
  #!/usr/bin/env bash
  set -euo pipefail
  # Separate from `just test` on purpose: this crate is excluded from the
  # workspace (own lockfile, spawns `bunx`), so the main gate never depends
  # on a Node toolchain. CI runs it as its own job.
  #
  # STRICT makes a missing `bunx` a failure rather than a skip — invoking this
  # recipe is an explicit request for conformance results, and a silent skip
  # here is indistinguishable from a pass.
  cd crates/turbomcp-conformance
  # Being outside the workspace also puts this crate outside `just test`'s fmt
  # and clippy passes, which is how it accumulated drift unnoticed. Same bar as
  # everything else, enforced here since nowhere else covers it.
  cargo fmt -- --check
  cargo clippy --locked --all-targets -- -D warnings
  # Both directions. The server suite scores the server the harness connects
  # to; the client suite scores the client it spawns. Passing one says nothing
  # about the other — the client's missing standalone SSE stream survived
  # precisely because only the server had ever been measured.
  cargo test --locked --lib
  TURBOMCP_CONFORMANCE_STRICT=1 cargo test --locked --test conformance_server -- --nocapture
  TURBOMCP_CONFORMANCE_STRICT=1 cargo test --locked --test conformance_client -- --nocapture
  TURBOMCP_CONFORMANCE_STRICT=1 TURBOMCP_CONFORMANCE_UPSTREAM=1 cargo test --locked --test conformance_client -- --nocapture

# Score the repo with the conformance suite's SEP-1730 tier-check (needs bun,
# Node and a logged-in gh). Prints the Markdown report.
[group: 'test']
tier-check port='3101':
  #!/usr/bin/env bash
  set -euo pipefail
  # tier-check runs the unmodified upstream fixtures against a server that is
  # already running, at each listed revision's own wire, and reads the repo's
  # governance (triage, releases, policy files) from GitHub. Its exit code
  # covers the required conformance scenarios only.
  cd crates/turbomcp-conformance
  cargo build --locked --bins
  pkg=$(sed -n 's/^pub const CONFORMANCE_PKG: &str = "\(.*\)";$/\1/p' src/harness.rs)
  [ -n "$pkg" ] || { echo "could not read CONFORMANCE_PKG from src/harness.rs" >&2; exit 1; }
  ./target/debug/conformance-server {{port}} &
  server=$!
  trap 'kill $server 2>/dev/null || true' EXIT
  for _ in $(seq 1 50); do
    curl -s -o /dev/null "http://127.0.0.1:{{port}}/mcp" && break
    sleep 0.1
  done
  GITHUB_TOKEN="${GITHUB_TOKEN:-$(gh auth token)}" \
    bunx --minimum-release-age 259200 --ignore-scripts "$pkg" tier-check \
      --repo Epistates/turbomcp --branch main \
      --conformance-server-url "http://127.0.0.1:{{port}}/mcp" \
      --client-cmd "$PWD/target/debug/conformance-client" \
      --requirements 2025-11-25,2026-07-28 --output markdown

# Run the cross-SDK interop suite against the official Rust SDK (rmcp)
[group: 'test']
interop:
  #!/usr/bin/env bash
  set -euo pipefail
  # Excluded from the workspace for rmcp's dependency tree, so `just test`
  # never pays for it. CI runs it as its own job.
  cd crates/turbomcp-interop
  # Being outside the workspace puts this crate outside `just test`'s fmt and
  # clippy too. Same bar, enforced here since nowhere else covers it.
  cargo fmt -- --check
  cargo clippy --locked --all-targets -- -D warnings
  TURBOMCP_INTEROP_REQUIRE=1 cargo test --locked -- --nocapture

# Run tests matching a pattern
[group: 'test']
filter PATTERN:
  cargo test {{PATTERN}} -- --nocapture

# =============================================================================
# Code Quality
# =============================================================================

# Format code using rustfmt
[group: 'quality']
fmt:
  @echo "Formatting code..."
  cargo fmt --all
  # The excluded crates are outside `--all` but inside CI's fmt check.
  cd crates/turbomcp-conformance && cargo fmt
  cd crates/turbomcp-interop && cargo fmt
  cd fuzz && cargo fmt
  cd crates/turbomcp-protocol/tests/arbitrary_precision && cargo fmt
  @echo "Code formatting completed"

# Check code formatting without making changes
[group: 'quality']
fmt-check:
  @echo "Checking code formatting..."
  cargo fmt --all -- --check
  cd crates/turbomcp-conformance && cargo fmt -- --check
  cd crates/turbomcp-interop && cargo fmt -- --check
  cd fuzz && cargo fmt -- --check
  cd crates/turbomcp-protocol/tests/arbitrary_precision && cargo fmt -- --check

# Run clippy linter
[group: 'quality']
lint:
  @echo "Linting code..."
  cargo clippy {{workspace_flags}} --all-targets -- -D warnings
  @echo "Linting completed"

# Auto-fix clippy warnings where possible
[group: 'quality']
lint-fix:
  @echo "Auto-fixing lint issues..."
  cargo clippy {{workspace_flags}} --all-targets --fix --allow-dirty

# Fast compile check without building
[group: 'quality']
check:
  @echo "Running fast check..."
  cargo check {{workspace_flags}} --all-targets

# Check with all features enabled
[group: 'quality']
check-all-features:
  @echo "Checking with all features..."
  cargo check {{workspace_flags}} {{all_features_flags}} --all-targets

# Check dependency tree
[group: 'quality']
check-deps:
  @echo "Checking dependencies..."
  cargo tree

# =============================================================================
# Security & Audit
# =============================================================================

# Check each published crate's public API against its last published 4.x.
# With no arguments, every published library crate; name crates to check
# only those. CI's `semver` job runs this recipe.
#
# From 4.0.0 on this is a gate: the version bump decides what may change.
# While the version is a pre-release, cargo-semver-checks would treat any bump
# as major and pass, so each crate is checked as a minor release instead and
# the breaks it finds are reported. Breaks are allowed in a pre-release, but
# only announced: the run fails when there are breaks and neither CHANGELOG.md's
# `[Unreleased]` section nor the current version's has a `### Upgrading from`
# section.
[group: 'quality']
semver-check *crates:
  #!/usr/bin/env bash
  set -euo pipefail
  command -v cargo-semver-checks >/dev/null 2>&1 || {
    echo "cargo-semver-checks is not installed: cargo install cargo-semver-checks" >&2
    exit 1
  }
  crates="{{crates}}"
  if [ -z "$crates" ]; then
    # turbomcp-macros is left out: semver-checks reads rustdoc JSON, which a
    # proc-macro crate doesn't produce (the facade's API covers it).
    crates=$(cargo metadata --no-deps --format-version 1 \
      | jq -r '.packages[] | select(.publish != [])
               | select(any(.targets[]; .kind | index("lib"))) | .name')
  fi
  case "{{version}}" in
    *-*) prerelease=1; release_type=(--release-type minor) ;;
    *) prerelease=0; release_type=() ;;
  esac
  summary="${GITHUB_STEP_SUMMARY:-/dev/null}"
  log=$(mktemp)
  trap 'rm -f "$log"' EXIT
  breaking=() failed=()
  for crate in $crates; do
    baseline=$(curl -sSf -H 'User-Agent: turbomcp-semver-check (+https://github.com/Epistates/turbomcp)' \
      "https://crates.io/api/v1/crates/$crate" 2>/dev/null \
      | jq -r '[.versions[] | select(.yanked == false) | .num
               | select(startswith("4."))] | first // empty') || baseline=
    if [ -z "$baseline" ]; then
      echo "$crate: no published 4.x to compare against; skipped"
      continue
    fi
    echo "::group::$crate against $baseline"
    status=0
    cargo semver-checks check-release --package "$crate" \
      --baseline-version "$baseline" "${release_type[@]}" 2>&1 | tee "$log" || status=$?
    echo "::endgroup::"
    if grep -q 'semver requires new major version' "$log"; then
      breaking+=("$crate")
      [ "$prerelease" = 1 ] || failed+=("$crate")
    elif [ "$status" != 0 ]; then
      failed+=("$crate")
    fi
  done
  if [ "${#breaking[@]}" != 0 ]; then
    echo "Breaking changes since the last published 4.x: ${breaking[*]}" | tee -a "$summary"
    if [ "$prerelease" = 1 ]; then
      # The breaks are announced under [Unreleased] while they're unreleased,
      # and under this version's own section once a release commit dates it.
      section() { awk -v h="## [$1]" 'index($0, h) == 1 { on = 1; next } on && /^## \[/ { exit } on' CHANGELOG.md; }
      if grep -q '^### Upgrading from ' <<<"$(section Unreleased)"; then
        echo "CHANGELOG.md [Unreleased] has an Upgrading section; check it names each break above." | tee -a "$summary"
      elif grep -q '^### Upgrading from ' <<<"$(section "{{version}}")"; then
        echo "CHANGELOG.md [{{version}}] has an Upgrading section; check it names each break above." | tee -a "$summary"
      else
        echo "::error::breaking changes, but neither CHANGELOG.md [Unreleased] nor [{{version}}] has a '### Upgrading from' section" | tee -a "$summary"
        exit 1
      fi
    fi
  fi
  if [ "${#failed[@]}" != 0 ]; then
    echo "::error::semver check failed for: ${failed[*]}" | tee -a "$summary"
    exit 1
  fi

# Security audit of dependencies
[group: 'security']
audit:
  #!/usr/bin/env bash
  set -euo pipefail
  # Each lockfile can reference unique sparse-index entries. --no-fetch
  # would skip yank checks for those packages on a clean CI runner.
  # cargo-audit can exit successfully after printing registry lookup errors.
  # Keep the scanner exit code and reject incomplete yank checks as well.
  log=$(mktemp)
  trap 'rm -f "$log"' EXIT
  args=(audit --deny warnings --color never)
  if [[ -n "${TURBOMCP_AUDIT_DB:-}" ]]; then args+=(--db "$TURBOMCP_AUDIT_DB"); fi
  for file in Cargo.lock crates/turbomcp-{conformance,interop}/Cargo.lock fuzz/Cargo.lock \
              crates/turbomcp/tests/renamed_dependency/Cargo.lock \
              crates/turbomcp-protocol/tests/arbitrary_precision/Cargo.lock; do
    cargo "${args[@]}" --file "$file" 2>&1 | tee "$log"
    if grep -Eq '^(error|warning):' "$log"; then
      echo "Audit incomplete or reported warnings for $file" >&2
      exit 1
    fi
  done

# Fuzz every untrusted-input decoder briefly (needs nightly + cargo-fuzz)
[group: 'security']
fuzz secs='30':
  #!/usr/bin/env bash
  set -euo pipefail
  # The bounded regression run that used to be a CI job: each target must build
  # under the sanitizer and survive `secs` without a crash. A guard, not a
  # campaign — see `fuzz-long`. Setup:
  #   rustup toolchain install nightly && cargo install cargo-fuzz
  #
  # cargo-fuzz defaults --target to the triple it was itself compiled for, which
  # for the prebuilt musl binary means building targets for musl, where ASan is
  # unsupported. Pin to the actual host triple.
  host="$(rustc +nightly -vV | sed -n 's/^host: //p')"
  cd fuzz
  for target in codec_decode mcp_header_codec uri_template sonic_decode \
                decode_frame line_framer request_state request_binding composite_cursor \
                header_mirrors http_headers client_ip sse_stream wire_convert client_answers \
                auth_parsers telemetry_propagation; do
    echo "==> fuzzing $target for {{secs}}s"
    # The generated corpus, then the checked-in seeds (read-only), with the
    # MCP dictionary: unguided, a JSON target never reaches a real message.
    mkdir -p "corpus/$target"
    seeds=""; [ -d "seeds/$target" ] && seeds="seeds/$target"
    cargo +nightly fuzz run "$target" --target "$host" "corpus/$target" $seeds -- \
      -dict=mcp.dict -max_total_time={{secs}} -rss_limit_mb=4096
  done
  echo "All fuzz targets survived {{secs}}s each."

# A real campaign against one target. `just fuzz-long codec_decode 3600`.
[group: 'security']
fuzz-long target secs='3600':
  #!/usr/bin/env bash
  set -euo pipefail
  host="$(rustc +nightly -vV | sed -n 's/^host: //p')"
  cd fuzz
  mkdir -p "corpus/{{target}}"
  seeds=""; [ -d "seeds/{{target}}" ] && seeds="seeds/{{target}}"
  cargo +nightly fuzz run "{{target}}" --target "$host" "corpus/{{target}}" $seeds -- \
    -dict=mcp.dict -max_total_time={{secs}} -rss_limit_mb=4096

# Comprehensive security analysis
[group: 'security']
security: audit

# =============================================================================
# Documentation
# =============================================================================

# Generate and open documentation
[group: 'docs']
docs:
  @echo "Generating documentation..."
  cargo doc --workspace --no-deps --open
  @echo "Documentation generated"

# Build documentation without opening
[group: 'docs']
docs-build:
  @echo "Building documentation..."
  cargo doc --workspace --no-deps

# Check documentation for broken links and issues
[group: 'docs']
docs-check: test-docs docs-links
  @echo "Checking documentation..."
  cargo doc --workspace --no-deps --document-private-items

# Check local file links in maintained Markdown (historical audits excluded)
[group: 'docs']
docs-links:
  python3 scripts/check_docs.py

# Build docs exactly as docs.rs does, failing on any warning (needs nightly)
[group: 'docs']
docs-rs:
  #!/usr/bin/env bash
  set -euo pipefail
  # nightly + `--cfg docsrs` so the `doc(cfg(feature = ...))` labels compile.
  #
  # This is the ONLY enforcement of rustdoc correctness — there is no CI job,
  # because docs.rs's configuration needs nightly and CI is stable-only. A broken
  # doc build is invisible until it renders wrong on docs.rs, so `just test` runs
  # this as its last step.
  #
  # turbomcp-protocol is exempt: its @generated types embed the spec's prose,
  # which rustdoc misreads as code (same reason it opts out of doctests).
  if ! rustup toolchain list | grep -q '^nightly'; then
    echo "error: this check needs a nightly toolchain (docs.rs builds on one)." >&2
    echo "       rustup toolchain install nightly" >&2
    exit 1
  fi
  echo "Building docs in the docs.rs configuration..."
  RUSTDOCFLAGS="--cfg docsrs -D warnings" cargo +nightly doc \
    --workspace --all-features --no-deps
  echo "Rustdoc clean"

# =============================================================================
# Coverage
# =============================================================================

# Generate test coverage report
[group: 'coverage']
coverage:
  #!/usr/bin/env bash
  echo "Generating coverage report..."
  if command -v cargo-llvm-cov >/dev/null 2>&1; then
    cargo llvm-cov --html --output-dir {{coverage_dir}} {{workspace_flags}} \
      {{all_features_flags}} {{coverage_targets}} --ignore-filename-regex '{{coverage_ignore}}'
    echo "Coverage report generated in {{coverage_dir}}/index.html"
  else
    echo "cargo-llvm-cov not installed. Install with: cargo install cargo-llvm-cov"
  fi

# Show the coverage summary, and fail below the floor CI enforces
[group: 'coverage']
coverage-text:
  #!/usr/bin/env bash
  set -euo pipefail
  if ! command -v cargo-llvm-cov >/dev/null 2>&1; then
    echo "cargo-llvm-cov not installed. Install with: cargo install cargo-llvm-cov"
    exit 1
  fi
  cargo llvm-cov {{workspace_flags}} {{all_features_flags}} {{coverage_targets}} \
    --summary-only --ignore-filename-regex '{{coverage_ignore}}'
  COVERAGE=$(cargo llvm-cov report --json --summary-only \
    --ignore-filename-regex '{{coverage_ignore}}' | jq -r '.data[0].totals.lines.percent')
  if ! printf '%s' "$COVERAGE" | grep -Eq '^[0-9]+(\.[0-9]+)?$'; then
    echo "could not parse a coverage percentage (got '${COVERAGE}')" >&2
    exit 1
  fi
  printf 'Line coverage: %.2f%% (floor %s%%)\n' "$COVERAGE" '{{coverage_min}}'
  if awk -v c="$COVERAGE" -v m='{{coverage_min}}' 'BEGIN { exit !(c < m) }'; then
    echo "Coverage is below the {{coverage_min}}% floor CI enforces" >&2
    exit 1
  fi

# Generate coverage using tarpaulin
[group: 'coverage']
coverage-tarpaulin:
  #!/usr/bin/env bash
  echo "Generating coverage with tarpaulin..."
  if command -v cargo-tarpaulin >/dev/null 2>&1; then
    cargo tarpaulin --out html --output-dir {{coverage_dir}}
    echo "Coverage report generated in {{coverage_dir}}/tarpaulin-report.html"
  else
    echo "cargo-tarpaulin not installed. Install with: cargo install cargo-tarpaulin"
  fi

# =============================================================================
# Benchmarking
# =============================================================================

# Run the wall-clock benchmarks (instruction counts are `bench-instructions`)
[group: 'bench']
benchmarks:
  @echo "Running benchmarks..."
  cargo bench -p turbomcp --bench dispatch
  @echo "Benchmarks completed"

# Instruction counts for the dispatch hot path, under Valgrind (Linux only),
# with a 5% budget over the baseline compared with. Needs valgrind and
# gungraun-runner at the version the workspace pins. Options go to gungraun:
# `just bench-instructions --save-baseline=main` on main, then
# `just bench-instructions --baseline=main` on a change. CI does the same with
# the change's base revision.
[group: 'bench']
bench-instructions *args:
  #!/usr/bin/env bash
  set -euo pipefail
  want=$(sed -n 's/^gungraun = "=\(.*\)"$/\1/p' Cargo.toml)
  have=$(gungraun-runner --version 2>/dev/null | awk '{print $2}' || true)
  if [ "$have" != "$want" ]; then
    echo "error: needs gungraun-runner $want (found: ${have:-none})." >&2
    echo "       cargo install gungraun-runner --version $want --locked" >&2
    exit 1
  fi
  cargo bench -p turbomcp --bench dispatch_instructions --locked -- {{args}}

# The performance sweep: the dispatch benchmark,
# the turbomcp/rmcp comparison (pipe and HTTP), and the load test, with the
# machine and toolchain recorded beside the results in target/perf/<time>/.
# About an hour; run it on a quiet machine.
[group: 'bench']
perf-sweep:
  #!/usr/bin/env bash
  set -euo pipefail
  out="target/perf/$(date +%Y%m%d-%H%M%S)"
  mkdir -p "$out"
  {
    echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "revision: $(git rev-parse HEAD)"
    echo "rustc: $(rustc -V)"
    echo "os: $(uname -srm)"
    if [ "$(uname)" = Darwin ]; then
      echo "cpu: $(sysctl -n machdep.cpu.brand_string)"
      echo "cores: $(sysctl -n hw.ncpu)"
      echo "memory_bytes: $(sysctl -n hw.memsize)"
    else
      echo "cpu: $(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2-)"
      echo "cores: $(nproc)"
    fi
  } > "$out/machine.txt"
  cargo bench -p turbomcp --bench dispatch --locked 2>&1 | tee "$out/dispatch.txt"
  (cd crates/turbomcp-interop && cargo bench --bench sdk_comparison --locked) 2>&1 | tee "$out/sdk_comparison.txt"
  (cd crates/turbomcp-interop && TURBOMCP_LOAD_OUT="../../$out/load.csv" \
    cargo test --release --locked --test load -- --ignored --nocapture) 2>&1 | tee "$out/load.txt"
  echo "Results in $out"

# A soak run: one HTTP server under mixed traffic for `secs` (default four
# hours), failing on errors or on growth that doesn't level off. Samples go to
# target/soak/<unix time>.csv. See crates/turbomcp/tests/soak.rs.
[group: 'bench']
soak secs='14400':
  TURBOMCP_SOAK_SECS={{quote(secs)}} cargo test --release --locked -p turbomcp --all-features --test soak -- --ignored --nocapture

# Run basic performance test
[group: 'bench']
performance-test:
  #!/usr/bin/env bash
  echo "Running performance test..."
  cargo run --release --example hello_world &
  sleep 2
  echo "Basic performance test completed"
  pkill -f hello_world || true
  echo "Performance test completed"

# Generate flamegraph performance profile
[group: 'bench']
flamegraph:
  #!/usr/bin/env bash
  echo "Generating flamegraph..."
  if command -v cargo-flamegraph >/dev/null 2>&1; then
    cargo flamegraph --example hello_world
    echo "Flamegraph generated as flamegraph.svg"
  else
    echo "cargo-flamegraph not installed. Install with: cargo install flamegraph"
  fi

# =============================================================================
# Development Workflow
# =============================================================================

# Start development workflow with file watching
[group: 'dev']
dev:
  #!/usr/bin/env bash
  echo "Starting {{project_name}} development mode..."
  if command -v cargo-watch >/dev/null 2>&1; then
    cargo watch -x "check" -x "test" -x "clippy"
  else
    echo "cargo-watch not installed. Install with: cargo install cargo-watch"
    echo "Running single check instead..."
    just check
  fi

# Watch files and run tests on changes
[group: 'dev']
watch:
  #!/usr/bin/env bash
  echo "Watching for file changes..."
  if command -v cargo-watch >/dev/null 2>&1; then
    cargo watch -x "test"
  else
    echo "cargo-watch not installed. Install with: cargo install cargo-watch"
    echo "Running single test instead..."
    just test
  fi

# Watch files and run check on changes
[group: 'dev']
watch-check:
  #!/usr/bin/env bash
  echo "Watching for file changes (check only)..."
  if command -v cargo-watch >/dev/null 2>&1; then
    cargo watch -x "check"
  else
    echo "cargo-watch not installed. Install with: cargo install cargo-watch"
    echo "Running single check instead..."
    just check
  fi

# =============================================================================
# Examples and Demos
# =============================================================================

# Build all examples
[group: 'examples']
examples:
  @echo "Building examples..."
  cargo build --examples
  @echo "Examples build completed"

# Run hello_world example
[group: 'examples']
demo-hello:
  @echo "Running hello_world demo..."
  cargo run --example hello_world

# Run minimal_turbomcp example
[group: 'examples']
demo-minimal:
  @echo "Running minimal example..."
  cargo run --example minimal_turbomcp

# Run basic example
[group: 'examples']
demo-basic:
  @echo "Running basic example..."
  cargo run --example basic

# Run TCP-only server example
[group: 'examples']
demo-tcp:
  @echo "Running TCP-only server example..."
  cargo run --example tcp_only_server

# =============================================================================
# Release Management
# =============================================================================

# Build and test release version
[group: 'release']
release: clean build-release test
  #!/usr/bin/env bash
  echo "{{project_name}} v{{version}} release ready!"
  echo "Binary size analysis:"
  cargo bloat --release --crates || echo "cargo-bloat not installed"
  echo "Release build completed and verified"

# Prepare for release (version bump, changelog, etc.)
[group: 'release']
pre-release: test audit docs-check
  #!/usr/bin/env bash
  echo "Preparing release..."
  echo "Current version: {{version}}"
  echo "Git branch: {{git_branch}}"
  echo "Git hash: {{git_hash}}"
  echo "Pre-release checks completed"

# Print the order the crates must be published in
[group: 'release']
publish-order:
  #!/usr/bin/env bash
  set -euo pipefail
  # Cargo resolves versioned dev dependencies for the packaged lockfile.
  # Path-only dev fixtures (including the facade used to test macros) are
  # stripped. Resolve the graph before printing anything to reject cycles.
  cargo metadata --locked --no-deps --format-version 1 | python3 -c '
  import graphlib, json, sys
  packages = {p["name"]: p for p in json.load(sys.stdin)["packages"] if p["publish"] != []}
  if not packages:
      sys.exit("No publishable crates")
  graph = {}
  for name, package in sorted(packages.items()):
      siblings = set()
      for dep in package["dependencies"]:
          if dep["kind"] == "dev" and dep["req"] == "*":
              continue
          sibling = dep["name"]
          if sibling not in packages:
              if "path" in dep:
                  sys.exit(f"{name}: unpublished path dependency {sibling}")
              continue
          pin = "=" + package["version"]
          if dep["req"] != pin:
              sys.exit(f"{name}: {sibling} must require {pin}")
          siblings.add(sibling)
      graph[name] = sorted(siblings)
  order = tuple(graphlib.TopologicalSorter(graph).static_order())
  print(*order, sep="\n")
  '

# Check version consistency, crates.io metadata, and packaged file lists
[group: 'release']
publish-check:
  #!/usr/bin/env bash
  set -euo pipefail
  # Note what is *not* here: building each packaged tarball. Both `cargo publish
  # --dry-run` and `cargo package` resolve dependencies against crates.io, where
  # a packaged crate's path deps have become registry deps — so on the first
  # release of a version every crate but the graph roots fails, because its
  # siblings do not exist on the index yet. That is a property of publishing a
  # workspace, not something to work around, and it is exactly why `just
  # publish` goes in dependency order.
  #
  # What is checkable without resolution: one shared version, the metadata
  # crates.io requires, and the file list each crate would ship.

  echo "== versions =="
  versions=$(cargo metadata --no-deps --format-version 1 \
    | jq -r '[.packages[] | select(.publish != []) | .version] | unique | .[]')
  echo "$versions" | sed 's/^/  /'
  if [ "$(echo "$versions" | wc -l | tr -d ' ')" != "1" ]; then
    echo "  ERROR: publishable crates disagree on the version" >&2
    exit 1
  fi

  echo
  echo "== required metadata =="
  missing=$(cargo metadata --no-deps --format-version 1 | jq -r '
    .packages[] | select(.publish != [])
    | . as $p
    | [ (if $p.description then empty else "description" end)
      , (if $p.license then empty else "license" end)
      , (if $p.repository then empty else "repository" end)
      , (if $p.readme then empty else "readme" end)
      ] as $gaps
    | if ($gaps | length) > 0 then "\($p.name): missing \($gaps | join(", "))" else empty end')
  if [ -n "$missing" ]; then
    echo "$missing" | sed 's/^/  /' >&2
    exit 1
  fi
  echo "  all crates carry description, license, repository, readme"

  echo
  echo "== packaged file counts =="
  order=$(just publish-order)
  for crate in $order; do
    n=$(cargo package --list -p "$crate" --allow-dirty | wc -l | tr -d ' ')
    printf '  %-26s %s files\n' "$crate" "$n"
  done

  echo
  echo "Publish order:"
  echo "$order" | sed 's/^/  /'

# Publish every crate to crates.io in dependency order (needs CONFIRM=yes)
[group: 'release']
publish:
  #!/usr/bin/env bash
  set -euo pipefail
  # Guarded because it cannot be undone: crates.io allows yanking, not deletion.
  order=$(just publish-order)
  if [ "${CONFIRM:-}" != "yes" ]; then
    echo "Would publish {{version}} in this order:"
    echo "$order" | sed 's/^/  /'
    echo
    echo "This is irreversible — crates.io allows yanking, not deletion."
    echo "Re-run with CONFIRM=yes to publish."
    exit 0
  fi
  for crate in $order; do
    echo "==> publishing $crate"
    cargo publish -p "$crate"
    # crates.io indexes asynchronously; the next crate's dependency on this one
    # is unresolvable until it lands. `cargo publish` waits for the index by
    # default, but a short settle keeps a slow index from failing the chain.
    sleep 15
  done
  echo "Published {{version}}."

# =============================================================================
# Utilities
# =============================================================================

# Clean build artifacts and temporary files
[group: 'util']
clean:
  #!/usr/bin/env bash
  echo "Cleaning build artifacts..."
  cargo clean
  rm -rf {{coverage_dir}}
  rm -rf {{target_dir}}
  rm -f flamegraph.svg
  rm -f perf.data*
  rm -f *.profraw
  echo "Cleaned successfully"

# Clean and update dependencies
[group: 'util']
clean-deps:
  @echo "Cleaning and updating dependencies..."
  cargo clean
  cargo update
  @echo "Dependencies updated"

# =============================================================================
# Statistics and Analysis
# =============================================================================

# Show project statistics
[group: 'stats']
stats:
  #!/usr/bin/env bash
  echo "{{project_name}} Project Statistics"
  echo "Version: {{version}}"
  echo "Git Branch: {{git_branch}}"
  echo "Git Hash: {{git_hash}}"
  echo ""
  echo "Lines of Code:"
  find {{crates_dir}} -name "*.rs" -exec cat {} + | wc -l | xargs echo "  Rust:"
  find . -name "Cargo.toml" | wc -l | xargs echo "  Cargo.toml files:"
  echo ""
  echo "Dependencies:"
  cargo tree --depth 1 | grep -E '^[a-zA-Z]' | wc -l | xargs echo "  Direct dependencies:"
  echo ""
  echo "Crates:"
  ls {{crates_dir}} | wc -l | xargs echo "  Total crates:"

# Analyze binary size and dependencies
[group: 'stats']
bloat-check:
  #!/usr/bin/env bash
  echo "Analyzing binary bloat..."
  if command -v cargo-bloat >/dev/null 2>&1; then
    cargo bloat --release
    cargo bloat --release --crates
  else
    echo "cargo-bloat not installed. Install with: cargo install cargo-bloat"
    echo "Using basic size analysis instead..."
    ls -lh target/release/turbomcp-* 2>/dev/null || echo "No release binaries found. Run 'just build-release' first."
  fi

# Check for outdated dependencies
[group: 'stats']
outdated:
  #!/usr/bin/env bash
  echo "Checking for outdated dependencies..."
  if command -v cargo-outdated >/dev/null 2>&1; then
    cargo outdated
  else
    echo "cargo-outdated not installed. Install with: cargo install cargo-outdated"
  fi

# Show current build configuration
[group: 'stats']
config:
  #!/usr/bin/env bash
  echo "{{project_name}} Configuration"
  echo "Rust Version: $(rustc --version)"
  echo "Cargo Version: $(cargo --version)"
  echo "Project Version: {{version}}"
  echo "Target Directory: {{target_dir}}"

# =============================================================================
# CI/CD Integration
# =============================================================================

# Prepare for CI environment
[group: 'ci']
ci-prepare:
  @echo "Preparing CI environment..."
  rustup component add rustfmt clippy
  @echo "CI environment prepared"

# Run CI test pipeline
[group: 'ci']
ci-test: ci-prepare fmt-check lint test test-examples audit
  @echo "CI test pipeline completed"

# Run CI build pipeline
[group: 'ci']
ci-build: ci-prepare build build-release
  @echo "CI build pipeline completed"

# =============================================================================
# Git Hooks
# =============================================================================

# Install git pre-commit hooks
[group: 'git']
git-hooks:
  #!/usr/bin/env bash
  echo "Installing git hooks..."
  echo "#!/bin/sh" > .git/hooks/pre-commit
  echo "just pre-commit" >> .git/hooks/pre-commit
  chmod +x .git/hooks/pre-commit
  echo "Git hooks installed"

# Run pre-commit checks
[group: 'git']
pre-commit: fmt-check lint test
  @echo "Pre-commit checks passed"

# =============================================================================
# Reporting
# =============================================================================

# Generate comprehensive project report
[group: 'report']
report:
  #!/usr/bin/env bash
  echo "Generating {{project_name}} Project Report"
  {
    echo "# {{project_name}} Project Report"
    echo "Generated: $(date -u '+%Y-%m-%d_%H:%M:%S_UTC')"
    echo "Version: {{version}}"
    echo "Git: {{git_branch}}@{{git_hash}}"
    echo ""
    echo "## Build Status"
    just check &>/dev/null && echo "Build: PASSING" || echo "Build: FAILING"
    just test &>/dev/null && echo "Tests: PASSING" || echo "Tests: FAILING"
    just lint &>/dev/null && echo "Linting: PASSING" || echo "Linting: FAILING"
    echo ""
  } > project-report.md
  just stats >> project-report.md
  echo "Report generated: project-report.md"

# Local Variables:
# mode: makefile
# End:
# vim: set ft=make :
