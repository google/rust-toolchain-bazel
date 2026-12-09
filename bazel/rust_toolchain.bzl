# Copyright 2026 Google LLC
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#    https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Module extension that overlays `@rust-raw` and runs `cargo-to-bazel`."""

# Default Cargo package names to export via `cargo-to-bazel`. Covers the
# 19-crate `rustc_errors` closure plus the manually overlaid `rustc_proc_macro`
# bridge crate.
DEFAULT_TARGETS = [
    "rustc_errors",
    "rustc_proc_macro",
]

# `crate_universe` macro file providing `all_crate_deps` and `aliases` for
# `@rust-raw`'s external `crates.io` dependencies.
_CRATES_BZL = "@rust_toolchain_crates//:crates.bzl"

# Default visibility emitted on generated `BUILD` files so sibling `compiler/*`
# packages and downstream consumers can depend on exported crates.
_DEFAULT_VISIBILITY = "//visibility:public"

# Compiler flags applied to generated `rustc` targets:
#   - `--cap-lints=allow`: match upstream bootstrap/3P behavior so lints in
#     `rust-lang/rust` do not abort stage-0 builds.
#   - `--cfg=bootstrap`: select stage-0 bootstrap code paths (matching
#     `src/bootstrap/src/core/builder/cargo.rs`).
_DEFAULT_RUSTC_FLAGS = [
    "--cap-lints=allow",
    "--cfg=bootstrap",
]

# Extra `compile_data` labels keyed by Cargo package name for compiler crates
# that embed files via `include_str!` / `include_bytes!`.
_PACKAGE_COMPILE_DATA = {
    # `compiler/rustc_errors/src/codes.rs` embeds `E*.md` descriptions via
    # `include_str!("../../rustc_error_codes/src/error_codes/E*.md")`.
    "rustc_errors": [
        "//compiler/rustc_error_codes/src/error_codes:srcs",
    ],
}

_BUILD_FILE_NAMES = ("BUILD", "BUILD.bazel")

# Top-level entries created for `@rust-raw` itself (synthetic Bzlmod files and
# Git metadata) that must not be symlinked into the synthesized repository.
_IGNORED_SRC_ROOT_ENTRIES = (
    ".git",
    "BUILD",
    "BUILD.bazel",
    "MODULE.bazel",
    "REPO.bazel",
    "WORKSPACE",
    "WORKSPACE.bazel",
)

# Upper bound on visited overlay/generated directories to guard against cycles.
_MAX_TRAVERSAL_STEPS = 100000

# Temporary directory inside the synthesized repository used for cargo-to-bazel
# staging and Cargo target output; deleted before the repository rule returns.
_SCRATCH_DIR = ".rust_toolchain_scratch"

# Default timeout (seconds) for bootstrapping and running `cargo-to-bazel`,
# matching `rules_rust`'s `cargo_bazel_bootstrap` allowance for cold caches.
_DEFAULT_TIMEOUT = 900

def _child_path(root, rel_dir):
    return root.get_child(rel_dir) if rel_dir else root

def _join_rel(rel_dir, name):
    return (rel_dir + "/" + name) if rel_dir else name

def _sorted_entries(directory):
    return sorted(directory.readdir(), key = lambda entry: entry.basename)

def _validate_targets(targets):
    if not targets:
        fail("rust_toolchain: `targets` must contain at least one Cargo package name.")
    for target in targets:
        if not target or target.startswith("-"):
            fail("rust_toolchain: invalid Cargo package name in `targets`: {}".format(repr(target)))
    return sorted({target: None for target in targets})

def _overlay_directories(repository_ctx, src_root, overlay_root, gen_root):
    """Materialize `@rust-toolchain` by merging overlay, generated, and source trees.

    Precedence (highest to lowest):
      1. `overlay_root` (`//bazel/rust-overlay`): symlinked directly so edits to
         existing manual BUILD files take effect without re-running the repo rule.
      2. `gen_root` (`cargo-to-bazel` staging directory): copied as regular files
         so `gen_root` can be removed without leaving duplicate packages.
      3. `src_root` (`@rust-raw`): symlinked at the coarsest untouched directory
         boundary to minimize symlink count.

    Generating BUILD files into `gen_root` and merging here avoids writing into
    `@rust-raw` through directory symlinks.
    """
    if overlay_root.exists and not overlay_root.is_dir:
        fail("Overlay path exists but is not a directory: {}".format(overlay_root))

    target_root = repository_ctx.path(".")
    stack = [""]

    for _ in range(_MAX_TRAVERSAL_STEPS):
        rel_dir = stack.pop()
        is_root = rel_dir == ""
        seen = {}
        has_build_file = False

        # 1. Manual overlay entries take highest precedence.
        overlay_dir = _child_path(overlay_root, rel_dir)
        if overlay_dir.exists and overlay_dir.is_dir:
            layer_has_build = False
            for entry in _sorted_entries(overlay_dir):
                name = entry.basename
                if is_root and name == _SCRATCH_DIR:
                    fail("Overlay root must not contain reserved name '{}'.".format(_SCRATCH_DIR))
                seen[name] = None
                full_rel = _join_rel(rel_dir, name)
                if entry.is_dir:
                    stack.append(full_rel)
                else:
                    if name in _BUILD_FILE_NAMES:
                        layer_has_build = True
                    repository_ctx.symlink(entry, target_root.get_child(full_rel))
            has_build_file = has_build_file or layer_has_build

        # 2. Generated BUILD files from `cargo-to-bazel`.
        gen_dir = _child_path(gen_root, rel_dir)
        if gen_dir.exists and gen_dir.is_dir:
            layer_has_build = False
            for entry in _sorted_entries(gen_dir):
                name = entry.basename
                if is_root and name == _SCRATCH_DIR:
                    fail("Generated root must not contain reserved name '{}'.".format(_SCRATCH_DIR))
                if name in seen:
                    continue
                if not entry.is_dir and has_build_file and name in _BUILD_FILE_NAMES:
                    continue
                seen[name] = None
                full_rel = _join_rel(rel_dir, name)
                if entry.is_dir:
                    stack.append(full_rel)
                else:
                    if name in _BUILD_FILE_NAMES:
                        layer_has_build = True
                    repository_ctx.file(
                        target_root.get_child(full_rel),
                        content = repository_ctx.read(entry),
                        executable = False,
                    )
            has_build_file = has_build_file or layer_has_build

        # 3. Raw upstream source entries (only descended into when overlaid/generated).
        src_dir = _child_path(src_root, rel_dir)
        if src_dir.exists and src_dir.is_dir:
            # Watch Cargo.toml for both generated and manually overlaid packages
            # so edits (including new transitive deps of overlaid crates) trigger
            # regeneration under `local_path_override`.
            if has_build_file:
                crate_manifest = src_dir.get_child("Cargo.toml")
                if crate_manifest.exists and not crate_manifest.is_dir:
                    repository_ctx.watch(crate_manifest)
            for entry in _sorted_entries(src_dir):
                name = entry.basename
                if is_root and name == _SCRATCH_DIR:
                    fail("Source root must not contain reserved name '{}'.".format(_SCRATCH_DIR))
                if is_root and name in _IGNORED_SRC_ROOT_ENTRIES:
                    continue
                if name in seen:
                    continue
                if not entry.is_dir and has_build_file and name in _BUILD_FILE_NAMES:
                    continue
                repository_ctx.symlink(entry, target_root.get_child(_join_rel(rel_dir, name)))

        if not stack:
            return

    fail(
        (
            "rust_toolchain overlay exceeded {} directory traversal steps; " +
            "tree too large or contains a symlink cycle?"
        ).format(_MAX_TRAVERSAL_STEPS),
    )

def _bin_ext(repository_ctx):
    return ".exe" if repository_ctx.os.name.lower().startswith("windows") else ""

def _get_host_rust_tools(repository_ctx):
    host_tools_dir = repository_ctx.path(repository_ctx.attr.host_tools_marker).dirname
    ext = _bin_ext(repository_ctx)
    cargo_bin = host_tools_dir.get_child("bin/cargo" + ext)
    rustc_bin = host_tools_dir.get_child("bin/rustc" + ext)
    if not cargo_bin.exists:
        fail("Host cargo binary not found at {}".format(cargo_bin))
    if not rustc_bin.exists:
        fail("Host rustc binary not found at {}".format(rustc_bin))
    repository_ctx.watch(cargo_bin)
    repository_ctx.watch(rustc_bin)
    return cargo_bin, rustc_bin

def _cargo_to_bazel_repository_impl(repository_ctx):
    repository_ctx.watch(repository_ctx.attr.workspace_manifest)
    repository_ctx.watch(repository_ctx.attr.workspace_lockfile)

    workspace_manifest = repository_ctx.path(repository_ctx.attr.workspace_manifest)
    if not workspace_manifest.exists:
        fail("Workspace Cargo.toml not found at {}".format(workspace_manifest))

    # Watch the crate manifest, optional build script, and entire `src/` tree
    # directly so adding or editing source files requires no manual file list.
    crate_dir = workspace_manifest.dirname.get_child("cargo-to-bazel")
    repository_ctx.watch(crate_dir.get_child("Cargo.toml"))
    repository_ctx.watch(crate_dir.get_child("build.rs"))
    src_dir = crate_dir.get_child("src")
    if not (src_dir.exists and src_dir.is_dir):
        fail("cargo-to-bazel source directory not found at {}".format(src_dir))
    repository_ctx.watch_tree(src_dir)

    cargo_bin, rustc_bin = _get_host_rust_tools(repository_ctx)

    args = [
        cargo_bin,
        "build",
        "--bin",
        "cargo-to-bazel",
        "--locked",
        "--release",
        "--target-dir",
        repository_ctx.path("."),
        "--manifest-path",
        workspace_manifest,
    ]

    # Clear RUSTC_*WRAPPER so host wrappers (e.g. sccache) cannot interfere with
    # bootstrapping `cargo-to-bazel`.
    env = {
        "RUSTC": str(rustc_bin),
        "RUSTC_WORKSPACE_WRAPPER": "",
        "RUSTC_WRAPPER": "",
    }

    repository_ctx.report_progress("Bootstrapping cargo-to-bazel")
    result = repository_ctx.execute(
        args,
        environment = env,
        timeout = repository_ctx.attr.timeout,
    )
    if result.return_code != 0:
        fail(
            "cargo build for cargo-to-bazel failed with exit code {}\nargv: {}\nstdout:\n{}\nstderr:\n{}".format(
                result.return_code,
                args,
                result.stdout,
                result.stderr,
            ),
        )

    binary_rel = "release/cargo-to-bazel" + _bin_ext(repository_ctx)
    if not repository_ctx.path(binary_rel).exists:
        fail("Expected bootstrapped cargo-to-bazel binary at {}".format(binary_rel))

    repository_ctx.file(
        "BUILD",
        content = 'exports_files([\n    "BUILD",\n    "{}",\n])\n'.format(binary_rel),
        executable = False,
    )

    if hasattr(repository_ctx, "repo_metadata"):
        return repository_ctx.repo_metadata(reproducible = True)
    return None

_cargo_to_bazel_repository = repository_rule(
    doc = "Bootstraps the `cargo-to-bazel` host binary using Cargo and `@rust_toolchain_host_tools`.",
    implementation = _cargo_to_bazel_repository_impl,
    attrs = {
        "host_tools_marker": attr.label(
            doc = "Anchor file in the `rust_host_tools` repository providing `bin/cargo` and `bin/rustc`.",
            default = Label("@rust_toolchain_host_tools//:BUILD.bazel"),
        ),
        "timeout": attr.int(
            doc = "Maximum duration in seconds for building `cargo-to-bazel`.",
            default = _DEFAULT_TIMEOUT,
        ),
        "workspace_lockfile": attr.label(
            doc = "Root `Cargo.lock` of the `rust-toolchain-bazel` workspace.",
            default = Label("//:Cargo.lock"),
        ),
        "workspace_manifest": attr.label(
            doc = "Root `Cargo.toml` of the `rust-toolchain-bazel` workspace.",
            default = Label("//:Cargo.toml"),
        ),
    },
)

def _read_rustc_release(repository_ctx, src_root):
    """Reads `@rust-raw`'s `src/version` and formats the nightly `CFG_RELEASE`."""
    version_path = src_root.get_child("src/version")
    if version_path.exists and version_path.is_dir:
        fail("`@rust-raw` src/version is a directory, not a file: {}".format(version_path))
    repository_ctx.watch(version_path)
    if not version_path.exists:
        fail("`@rust-raw` src/version not found at {}".format(version_path))
    raw_version = repository_ctx.read(version_path).strip()
    if not raw_version or any([ch in raw_version for ch in ("\n", "\r", " ", "\t")]):
        fail("`@rust-raw` src/version is invalid at {}: {}".format(version_path, repr(raw_version)))
    base_version = raw_version.split("-", 1)[0].split("+", 1)[0]
    parts = base_version.split(".")
    if len(parts) not in (2, 3) or not all([p.isdigit() and int(p, 10) <= 65535 for p in parts]):
        fail(
            "`@rust-raw` src/version does not start with a valid `major.minor[.patch]` version at {}: {}".format(
                version_path,
                repr(raw_version),
            ),
        )
    return base_version + "-nightly"

def _default_rustc_env(release):
    return {
        "CFG_RELEASE": release,
        "CFG_RELEASE_CHANNEL": "nightly",
        "RUSTC_INSTALL_BINDIR": "bin",
    }

def _run_cargo_to_bazel(repository_ctx, manifest_path, gen_root, cargo_target_dir, targets, rustc_env):
    cargo_bin, rustc_bin = _get_host_rust_tools(repository_ctx)

    # Use the logical repository path (without `.realpath`) so Bazel 9's repo
    # contents cache invalidates this repo whenever `cargo-to-bazel` rebuilds.
    cargo_to_bazel_dir = repository_ctx.path(repository_ctx.attr.cargo_to_bazel_marker).dirname
    cargo_to_bazel_bin = cargo_to_bazel_dir.get_child("release/cargo-to-bazel" + _bin_ext(repository_ctx))
    if not cargo_to_bazel_bin.exists:
        fail("Bootstrapped cargo-to-bazel binary not found at {}".format(cargo_to_bazel_bin))
    repository_ctx.watch(cargo_to_bazel_bin)

    args = [
        cargo_to_bazel_bin,
        "--crate_path",
        manifest_path,
        "--output_path",
        gen_root,
        "--locked",
        "--crates_bzl",
        _CRATES_BZL,
        "--default_visibility",
        _DEFAULT_VISIBILITY,
    ]
    for flag in _DEFAULT_RUSTC_FLAGS:
        args.append("--rustc_flag=" + flag)
    for key in sorted(rustc_env):
        args.append("--rustc_env={}={}".format(key, rustc_env[key]))
    for pkg in sorted(_PACKAGE_COMPILE_DATA):
        for label in _PACKAGE_COMPILE_DATA[pkg]:
            args.append("--compile_data={}={}".format(pkg, label))
    for target in targets:
        args.extend(["--target_name", target])

    # Clear RUSTC_*WRAPPER and *RUSTFLAGS so host wrappers (e.g. sccache) or
    # shell rustflags cannot affect `cargo metadata` when it probes `rustc`.
    env = {
        "CARGO": str(cargo_bin),
        "CARGO_ENCODED_RUSTFLAGS": "",
        "CARGO_TARGET_DIR": str(cargo_target_dir),
        "RUSTC": str(rustc_bin),
        "RUSTC_WORKSPACE_WRAPPER": "",
        "RUSTC_WRAPPER": "",
        "RUSTFLAGS": "",
    }

    repository_ctx.report_progress(
        "Generating BUILD files with cargo-to-bazel ({})".format(", ".join(targets)),
    )
    result = repository_ctx.execute(
        args,
        environment = env,
        timeout = repository_ctx.attr.timeout,
    )
    if result.return_code != 0:
        fail(
            "cargo-to-bazel failed with exit code {}\nargv: {}\nstdout:\n{}\nstderr:\n{}".format(
                result.return_code,
                args,
                result.stdout,
                result.stderr,
            ),
        )

def _rust_toolchain_repository_impl(repository_ctx):
    targets = _validate_targets(repository_ctx.attr.targets)

    repository_ctx.watch(repository_ctx.attr.rust_raw_manifest)
    manifest_path = repository_ctx.path(repository_ctx.attr.rust_raw_manifest)
    if not manifest_path.exists:
        fail("`@rust-raw` Cargo.toml not found at {}".format(manifest_path))
    src_root = manifest_path.dirname

    lockfile_path = src_root.get_child("Cargo.lock")
    if lockfile_path.exists and lockfile_path.is_dir:
        fail("`@rust-raw` Cargo.lock is a directory, not a file: {}".format(lockfile_path))
    repository_ctx.watch(lockfile_path)
    if not lockfile_path.exists:
        fail("`@rust-raw` Cargo.lock not found at {}".format(lockfile_path))

    rustc_env = _default_rustc_env(_read_rustc_release(repository_ctx, src_root))
    overlay_root = repository_ctx.path(repository_ctx.attr.overlay_anchor).dirname.get_child("rust-overlay")

    scratch_dir = repository_ctx.path(_SCRATCH_DIR)
    gen_root = scratch_dir.get_child("generated")
    cargo_target_dir = scratch_dir.get_child("cargo_target")

    _run_cargo_to_bazel(
        repository_ctx = repository_ctx,
        manifest_path = manifest_path,
        gen_root = gen_root,
        cargo_target_dir = cargo_target_dir,
        targets = targets,
        rustc_env = rustc_env,
    )
    _overlay_directories(
        repository_ctx = repository_ctx,
        src_root = src_root,
        overlay_root = overlay_root,
        gen_root = gen_root,
    )
    repository_ctx.delete(scratch_dir)

    # Do not mark reproducible: `_overlay_directories` creates cross-repo
    # symlinks pointing into `@rust-raw` and `//bazel/rust-overlay`, which embed
    # output-base-local paths and cannot be safely shared across output bases
    # via `--repo_contents_cache`.
    if hasattr(repository_ctx, "repo_metadata"):
        return repository_ctx.repo_metadata(reproducible = False)
    return None

_rust_toolchain_repository = repository_rule(
    doc = "Synthesizes the overlaid Rust toolchain repository using `cargo-to-bazel`.",
    implementation = _rust_toolchain_repository_impl,
    attrs = {
        "cargo_to_bazel_marker": attr.label(
            doc = "Anchor file in the bootstrapped `cargo-to-bazel` repository.",
            mandatory = True,
        ),
        "host_tools_marker": attr.label(
            doc = "Anchor file in the `rust_host_tools` repository providing `bin/cargo` and `bin/rustc`.",
            default = Label("@rust_toolchain_host_tools//:BUILD.bazel"),
        ),
        "overlay_anchor": attr.label(
            doc = "Anchor file in `//bazel` adjacent to the `rust-overlay` directory.",
            default = Label("//bazel:BUILD"),
        ),
        "rust_raw_manifest": attr.label(
            doc = "Root `Cargo.toml` of the raw `rust-lang/rust` repository.",
            default = Label("@rust-raw//:Cargo.toml"),
        ),
        "targets": attr.string_list(
            doc = "Cargo package names whose transitive workspace closure should be exported.",
            default = DEFAULT_TARGETS,
        ),
        "timeout": attr.int(
            doc = "Maximum duration in seconds for executing `cargo-to-bazel`.",
            default = _DEFAULT_TIMEOUT,
        ),
    },
)

def _select_config(module_ctx):
    # Only the root module or `rust-toolchain-bazel` itself configures the
    # singleton `@rust-toolchain` repository (matching `rules_rust`'s pattern).
    root_cfg = None
    own_cfg = None
    for mod in module_ctx.modules:
        if not (mod.is_root or mod.name == "rust-toolchain-bazel"):
            continue
        if len(mod.tags.configure) > 1:
            fail(
                "Module '{}' called rust_toolchain.configure more than once.".format(
                    mod.name or "<root>",
                ),
            )
        if not mod.tags.configure:
            continue
        if mod.is_root:
            root_cfg = mod.tags.configure[0]
        if mod.name == "rust-toolchain-bazel":
            own_cfg = mod.tags.configure[0]
    return root_cfg or own_cfg

def _rust_toolchain_impl(module_ctx):
    config = _select_config(module_ctx)
    targets = _validate_targets(config.targets if config else DEFAULT_TARGETS)

    _cargo_to_bazel_repository(
        name = "cargo_to_bazel_bootstrap",
    )

    _rust_toolchain_repository(
        name = "rust-toolchain",
        cargo_to_bazel_marker = "@cargo_to_bazel_bootstrap//:BUILD",
        targets = targets,
    )

    return module_ctx.extension_metadata(reproducible = True)

_CONFIGURE_TAG = tag_class(
    doc = "Configures the synthesized `@rust-toolchain` repository.",
    attrs = {
        "targets": attr.string_list(
            doc = "Cargo package names to pass as `--target_name` to `cargo-to-bazel`.",
            default = DEFAULT_TARGETS,
        ),
    },
)

rust_toolchain = module_extension(
    doc = "Overlays manual BUILD files onto `@rust-raw` and runs `cargo-to-bazel` to produce `@rust-toolchain`.",
    implementation = _rust_toolchain_impl,
    tag_classes = {
        "configure": _CONFIGURE_TAG,
    },
)
