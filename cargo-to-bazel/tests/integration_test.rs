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
    aliases = {
        "//crates/extra_util:extra_util": "renamed_util",
    },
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
