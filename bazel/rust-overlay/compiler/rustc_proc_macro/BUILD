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

load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rust_toolchain_crates//:crates.bzl", "all_crate_deps")

rust_library(
    name = "rustc_proc_macro",
    srcs = ["//library/proc_macro:srcs"],
    crate_root = "//library/proc_macro:src/lib.rs",
    edition = "2024",
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
    visibility = ["//visibility:public"],
    deps = all_crate_deps(normal = True),
)
