// Copyright 2026 Google LLC
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//    https://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::{env, fs, process};

const EXPECTED_HEADER: &str = "\
# Copyright 2026 Google LLC
#
# Licensed under the Apache License, Version 2.0 (the \"License\");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#    https://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an \"AS IS\" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.
";

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = env::temp_dir().join(format!("{prefix}-{}-{id}", process::id()));
        if path.exists() {
            fs::remove_dir_all(&path).expect("failed to clean stale temp directory");
        }
        fs::create_dir_all(&path).expect("failed to create temp directory");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn example_workspace_manifest() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/example_workspace/Cargo.toml")
}

fn cargo_to_bazel_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cargo-to-bazel")
}

fn read_build_file(root: &Path, relative_dir: &str) -> String {
    let path = root.join(relative_dir).join("BUILD");
    fs::read_to_string(&path)
        .unwrap_or_else(|err| panic!("expected BUILD file at {}: {err}", path.display()))
}

#[test]
fn exports_dependency_graph_for_requested_targets() {
    let out_dir = TempDir::new("cargo-to-bazel-integration");

    // Simulate a manually maintained overlay BUILD file that must not be overwritten.
    let overlay_dir = out_dir.path().join("crates/overlay_lib");
    fs::create_dir_all(&overlay_dir).expect("failed to create overlay directory");
    let overlay_content = "# Manual overlay BUILD file\n";
    fs::write(overlay_dir.join("BUILD"), overlay_content).expect("failed to write overlay BUILD");

    let output = Command::new(cargo_to_bazel_bin())
        .arg("--crate_path")
        .arg(example_workspace_manifest())
        .arg("--target_name")
        .arg("app")
        .arg("--target_name")
        .arg("second_root")
        .arg("--output_path")
        .arg(out_dir.path())
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(
        output.status.success(),
        "cargo-to-bazel failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/app"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_binary")

rust_binary(
    name = "app",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    deps = [
        "//crates/core_lib:core_lib",
        "//crates/overlay_lib:overlay_lib",
    ],
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/core_lib"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "core_lib",
    srcs = glob(["src/**/*.rs"]),
    aliases = {
        "//crates/extra_util:extra_util": "renamed_util",
    },
    edition = "2024",
    proc_macro_deps = [
        "//crates/macros:macros",
    ],
    deps = [
        "//crates/extra_util:extra_util",
        "//crates/util_lib:util_lib",
        "//third_party/external-helper",
    ],
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/macros"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_proc_macro")

rust_proc_macro(
    name = "macros",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    deps = [
        "//crates/util_lib:util_lib",
    ],
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/util_lib"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "util_lib",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/extra_util"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "extra_util",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/overlay_dep"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "overlay_dep",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/second_root"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "second_root",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    deps = [
        "//crates/util_lib:util_lib",
    ],
)
"#
        ),
    );

    // Existing overlay BUILD file must remain untouched.
    assert_eq!(read_build_file(out_dir.path(), "crates/overlay_lib"), overlay_content);

    // Unreferenced workspace members, dev-only dependencies, and out-of-workspace dependencies
    // must not have generated BUILD files.
    assert!(
        !out_dir.path().join("crates/unreferenced/BUILD").exists(),
        "unreferenced crate should not have a generated BUILD file"
    );
    assert!(
        !out_dir.path().join("crates/test_only/BUILD").exists(),
        "dev-only dependency should not have a generated BUILD file"
    );
    assert!(
        !out_dir.path().join("third_party/external-helper/BUILD").exists(),
        "out-of-workspace dependency should not have a generated BUILD file"
    );
}

#[test]
fn single_target_exports_only_its_transitive_closure() {
    let out_dir = TempDir::new("cargo-to-bazel-single-target");

    let output = Command::new(cargo_to_bazel_bin())
        .arg("-c")
        .arg(example_workspace_manifest())
        .arg("-t")
        .arg("second_root")
        .arg("-o")
        .arg(out_dir.path())
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(
        output.status.success(),
        "cargo-to-bazel failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert!(out_dir.path().join("crates/second_root/BUILD").exists());
    assert!(out_dir.path().join("crates/util_lib/BUILD").exists());
    assert!(!out_dir.path().join("crates/app/BUILD").exists());
    assert!(!out_dir.path().join("crates/core_lib/BUILD").exists());
    assert!(!out_dir.path().join("crates/macros/BUILD").exists());
}

#[test]
fn unknown_target_fails_with_clear_error() {
    let out_dir = TempDir::new("cargo-to-bazel-unknown-target");

    let output = Command::new(cargo_to_bazel_bin())
        .arg("-c")
        .arg(example_workspace_manifest())
        .arg("-t")
        .arg("does_not_exist")
        .arg("-o")
        .arg(out_dir.path())
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(!output.status.success(), "expected non-zero exit status for unknown target");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("does_not_exist"),
        "expected stderr to mention missing target name, got:\n{stderr}"
    );
}

#[test]
fn exports_non_standard_crate_root_and_edition() {
    let crate_dir = TempDir::new("cargo-to-bazel-custom-root-src");
    let out_dir = TempDir::new("cargo-to-bazel-custom-root-out");

    fs::write(
        crate_dir.path().join("Cargo.toml"),
        r#"[workspace]

[package]
name = "custom_leaf"
version = "0.1.0"
edition = "2021"
build = "build.rs"

[lib]
path = "lib.rs"

[[bin]]
name = "helper"
path = "src/bin/helper.rs"
edition = "2024"
"#,
    )
    .expect("failed to write Cargo.toml");
    fs::write(crate_dir.path().join("lib.rs"), "pub fn value() -> u32 { 1 }\n")
        .expect("failed to write lib.rs");
    fs::write(crate_dir.path().join("build.rs"), "fn main() {}\n")
        .expect("failed to write build.rs");
    fs::create_dir_all(crate_dir.path().join("src/bin")).expect("failed to create src/bin");
    fs::write(crate_dir.path().join("src/bin/helper.rs"), "fn main() {}\n")
        .expect("failed to write helper.rs");

    let output = Command::new(cargo_to_bazel_bin())
        .arg("--crate_path")
        .arg(crate_dir.path().join("Cargo.toml"))
        .arg("--target_name")
        .arg("custom_leaf")
        .arg("--output_path")
        .arg(out_dir.path())
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(
        output.status.success(),
        "cargo-to-bazel failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    assert_eq!(
        read_build_file(out_dir.path(), ""),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library")

rust_library(
    name = "custom_leaf",
    srcs = glob(
        include = ["**/*.rs"],
        exclude = [
            "build.rs",
            "src/bin/**",
        ],
    ),
    crate_root = "lib.rs",
    edition = "2021",
)

rust_binary(
    name = "helper",
    srcs = glob(["src/bin/**/*.rs"]),
    crate_root = "src/bin/helper.rs",
    edition = "2024",
    deps = [
        ":custom_leaf",
    ],
)
"#
        ),
    );
}

#[test]
fn exports_crate_universe_mode_with_overrides_and_locked() {
    let out_dir = TempDir::new("cargo-to-bazel-crate-universe");

    let output = Command::new(cargo_to_bazel_bin())
        .arg("--crate_path")
        .arg(example_workspace_manifest())
        .arg("--target_name")
        .arg("app")
        .arg("--output_path")
        .arg(out_dir.path())
        .arg("--locked")
        .arg("--crates_bzl")
        .arg("@rust_toolchain_crates//:crates.bzl")
        .arg("--default_visibility")
        .arg("//visibility:public")
        .arg("--rustc_flag")
        .arg("--cap-lints=allow")
        .arg("--rustc_flag=--cfg=bootstrap")
        .arg("--rustc_env=CFG_RELEASE=1.102.0-nightly")
        .arg("--rustc_env=EMPTY=")
        .arg("--rustc_env=KV=a=b")
        .arg("--compile_data=core_lib=//data:srcs")
        .arg("--compile_data=unreferenced=//data:unused")
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(
        output.status.success(),
        "cargo-to-bazel failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // `app` only has local workspace deps, so it should not load `crates.bzl`.
    assert_eq!(
        read_build_file(out_dir.path(), "crates/app"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_binary")

package(default_visibility = ["//visibility:public"])

rust_binary(
    name = "app",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "EMPTY": "",
        "KV": "a=b",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
    deps = [
        "//crates/core_lib:core_lib",
        "//crates/overlay_lib:overlay_lib",
    ],
)
"#
        ),
    );

    // `core_lib` has a local alias and an un-aliased external dep (`external-helper`), so it loads
    // only `all_crate_deps` and combines it with local `deps`.
    assert_eq!(
        read_build_file(out_dir.path(), "crates/core_lib"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rust_toolchain_crates//:crates.bzl", "all_crate_deps")

package(default_visibility = ["//visibility:public"])

rust_library(
    name = "core_lib",
    srcs = glob(["src/**/*.rs"]),
    aliases = {
        "//crates/extra_util:extra_util": "renamed_util",
    },
    compile_data = [
        "//data:srcs",
    ],
    edition = "2024",
    proc_macro_deps = [
        "//crates/macros:macros",
    ],
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "EMPTY": "",
        "KV": "a=b",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
    deps = [
        "//crates/extra_util:extra_util",
        "//crates/util_lib:util_lib",
    ] + all_crate_deps(normal = True),
)
"#
        ),
    );
}

#[test]
fn emits_resolved_crate_features_and_combined_aliases() {
    let root = TempDir::new("cargo-to-bazel-features-src");
    let out_dir = TempDir::new("cargo-to-bazel-features-out");

    let ext_dir = root.path().join("ext_pkg");
    let ws_dir = root.path().join("ws");
    fs::create_dir_all(ext_dir.join("src")).expect("failed to create ext_pkg/src");
    fs::create_dir_all(ws_dir.join("crates/consumer/src")).expect("failed to create consumer/src");
    fs::create_dir_all(ws_dir.join("crates/local_dep/src"))
        .expect("failed to create local_dep/src");

    fs::write(
        ext_dir.join("Cargo.toml"),
        "[package]\nname = \"ext-pkg\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(ext_dir.join("src/lib.rs"), "pub fn ext() -> u32 { 1 }\n").unwrap();

    fs::write(
        ws_dir.join("Cargo.toml"),
        "[workspace]\nresolver = \"2\"\nmembers = [\"crates/consumer\", \"crates/local_dep\"]\n",
    )
    .unwrap();
    fs::write(
        ws_dir.join("crates/local_dep/Cargo.toml"),
        "[package]\nname = \"local_dep\"\nversion = \"0.1.0\"\nedition = \"2024\"\n[features]\nnightly = []\n",
    )
    .unwrap();
    fs::write(ws_dir.join("crates/local_dep/src/lib.rs"), "pub fn loc() -> u32 { 2 }\n").unwrap();
    fs::write(
        ws_dir.join("crates/consumer/Cargo.toml"),
        r#"[package]
name = "consumer"
version = "0.1.0"
edition = "2024"

[dependencies]
ext_alias = { package = "ext-pkg", path = "../../../ext_pkg" }
loc_alias = { package = "local_dep", path = "../local_dep" }

[features]
default = ["nightly"]
nightly = ["loc_alias/nightly"]
"#,
    )
    .unwrap();
    fs::write(ws_dir.join("crates/consumer/src/lib.rs"), "pub fn use_both() {}\n").unwrap();

    let output = Command::new(cargo_to_bazel_bin())
        .arg("--crate_path")
        .arg(ws_dir.join("Cargo.toml"))
        .arg("--target_name")
        .arg("consumer")
        .arg("--output_path")
        .arg(out_dir.path())
        .arg("--crates_bzl")
        .arg("@rust_toolchain_crates//:crates.bzl")
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(
        output.status.success(),
        "cargo-to-bazel failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/local_dep"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "local_dep",
    srcs = glob(["src/**/*.rs"]),
    crate_features = [
        "nightly",
    ],
    edition = "2024",
)
"#
        ),
    );

    assert_eq!(
        read_build_file(out_dir.path(), "crates/consumer"),
        format!(
            "{EXPECTED_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rust_toolchain_crates//:crates.bzl", "aliases", "all_crate_deps")

rust_library(
    name = "consumer",
    srcs = glob(["src/**/*.rs"]),
    aliases = {
        "//crates/local_dep:local_dep": "loc_alias",
    } | aliases(normal = True),
    crate_features = [
        "default",
        "nightly",
    ],
    edition = "2024",
    deps = [
        "//crates/local_dep:local_dep",
    ] + all_crate_deps(normal = True),
)
"#
        ),
    );
}

#[test]
fn locked_flag_fails_without_lockfile() {
    let crate_dir = TempDir::new("cargo-to-bazel-locked-src");
    let out_dir = TempDir::new("cargo-to-bazel-locked-out");

    fs::write(
        crate_dir.path().join("Cargo.toml"),
        "[workspace]\n\n[package]\nname = \"unlocked\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::create_dir_all(crate_dir.path().join("src")).unwrap();
    fs::write(crate_dir.path().join("src/lib.rs"), "").unwrap();

    let output = Command::new(cargo_to_bazel_bin())
        .arg("--crate_path")
        .arg(crate_dir.path().join("Cargo.toml"))
        .arg("--target_name")
        .arg("unlocked")
        .arg("--output_path")
        .arg(out_dir.path())
        .arg("--locked")
        .output()
        .expect("failed to invoke cargo-to-bazel");

    assert!(!output.status.success(), "expected --locked to fail when Cargo.lock is missing");
    assert!(
        !crate_dir.path().join("Cargo.lock").exists(),
        "--locked must not create a Cargo.lock file"
    );
}

#[test]
fn rejects_malformed_and_duplicate_override_flags() {
    let out_dir = TempDir::new("cargo-to-bazel-bad-flags");
    let cases: &[&[&str]] = &[
        &["--rustc_env", "NO_EQUALS"],
        &["--rustc_env", "=missing_key"],
        &["--rustc_env", "DUP=1", "--rustc_env", "DUP=2"],
        &["--compile_data", "NO_EQUALS"],
        &["--compile_data", "core_lib="],
        &["--crates_bzl", ""],
    ];

    for extra_args in cases {
        let output = Command::new(cargo_to_bazel_bin())
            .arg("--crate_path")
            .arg(example_workspace_manifest())
            .arg("--target_name")
            .arg("second_root")
            .arg("--output_path")
            .arg(out_dir.path())
            .args(*extra_args)
            .output()
            .expect("failed to invoke cargo-to-bazel");
        assert!(
            !output.status.success(),
            "expected failure for args {extra_args:?}, got stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }
}
