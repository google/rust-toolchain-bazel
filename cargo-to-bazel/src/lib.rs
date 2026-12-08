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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use cargo_metadata::{
    DependencyKind, Metadata, MetadataCommand, Node, NodeDep, Package, PackageId, PackageName,
    Target,
};
use tracing::{info, warn};

const BUILD_FILE_HEADER: &str = "\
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

/// Configuration options for generating Bazel `BUILD` files from Cargo metadata.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Path to the input `Cargo.toml` manifest to inspect.
    pub crate_path: PathBuf,
    /// Root package names whose transitive dependency closure should be exported.
    pub target_names: Vec<String>,
    /// Root directory where generated `BUILD` files are written. Defaults to the workspace root.
    pub output_path: Option<PathBuf>,
}

/// Supported `rules_rust` rule kinds emitted into generated `BUILD` files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BazelRuleKind {
    RustBinary,
    RustDylibLibrary,
    RustLibrary,
    RustProcMacro,
    RustSharedLibrary,
    RustStaticLibrary,
}

impl BazelRuleKind {
    fn rule_name(self) -> &'static str {
        match self {
            Self::RustBinary => "rust_binary",
            Self::RustDylibLibrary => "rust_dylib_library",
            Self::RustLibrary => "rust_library",
            Self::RustProcMacro => "rust_proc_macro",
            Self::RustSharedLibrary => "rust_shared_library",
            Self::RustStaticLibrary => "rust_static_library",
        }
    }
}

/// A single Bazel target declaration to emit into a `BUILD` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelTarget {
    pub rule_kind: BazelRuleKind,
    pub name: String,
    pub aliases: BTreeMap<String, String>,
    pub proc_macro_deps: BTreeSet<String>,
    pub deps: BTreeSet<String>,
}

/// A planned `BUILD` file at a workspace-relative directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFile {
    /// Forward-slash path relative to the workspace root, or empty string for the root package.
    pub relative_dir: String,
    pub targets: Vec<BazelTarget>,
}

impl BuildFile {
    /// Renders this `BUILD` file into Starlark source text.
    pub fn render(&self) -> String {
        let mut out = String::from(BUILD_FILE_HEADER);
        out.push('\n');

        let loaded_rules: BTreeSet<&'static str> =
            self.targets.iter().map(|target| target.rule_kind.rule_name()).collect();
        out.push_str("load(\"@rules_rust//rust:defs.bzl\"");
        for rule in loaded_rules {
            write!(&mut out, ", \"{rule}\"").expect("writing to String cannot fail");
        }
        out.push_str(")\n");

        for target in &self.targets {
            out.push('\n');
            writeln!(&mut out, "{}(", target.rule_kind.rule_name())
                .expect("writing to String cannot fail");
            writeln!(&mut out, "    name = \"{}\",", target.name)
                .expect("writing to String cannot fail");

            if !target.aliases.is_empty() {
                out.push_str("    aliases = {\n");
                let mut aliases: Vec<(&String, &String)> = target.aliases.iter().collect();
                aliases.sort_by_key(|(label, _)| bazel_label_sort_key(label));
                for (label, alias_name) in aliases {
                    writeln!(&mut out, "        \"{label}\": \"{alias_name}\",")
                        .expect("writing to String cannot fail");
                }
                out.push_str("    },\n");
            }

            if !target.proc_macro_deps.is_empty() {
                out.push_str("    proc_macro_deps = [\n");
                let mut proc_macro_deps: Vec<&String> = target.proc_macro_deps.iter().collect();
                proc_macro_deps.sort_by_key(|label| bazel_label_sort_key(label));
                for dep in proc_macro_deps {
                    writeln!(&mut out, "        \"{dep}\",")
                        .expect("writing to String cannot fail");
                }
                out.push_str("    ],\n");
            }

            if !target.deps.is_empty() {
                out.push_str("    deps = [\n");
                let mut deps: Vec<&String> = target.deps.iter().collect();
                deps.sort_by_key(|label| bazel_label_sort_key(label));
                for dep in deps {
                    writeln!(&mut out, "        \"{dep}\",")
                        .expect("writing to String cannot fail");
                }
                out.push_str("    ],\n");
            }

            out.push_str(")\n");
        }

        out
    }
}

/// Runs `cargo metadata` on `options.crate_path` and writes generated `BUILD` files.
pub fn generate_build_files(options: &Options) -> Result<()> {
    info!("Loading metadata from `{}`.", options.crate_path.display());
    let metadata =
        MetadataCommand::new().manifest_path(&options.crate_path).exec().with_context(|| {
            format!("Failed to load cargo metadata from `{}`", options.crate_path.display())
        })?;

    let workspace_root =
        metadata.workspace_root.as_std_path().canonicalize().with_context(|| {
            format!("Failed to canonicalize workspace root `{}`", metadata.workspace_root)
        })?;

    let output_path = if let Some(path) = &options.output_path {
        fs::create_dir_all(path)
            .with_context(|| format!("Failed to create output directory `{}`", path.display()))?;
        path.canonicalize().with_context(|| {
            format!("Failed to canonicalize output directory `{}`", path.display())
        })?
    } else {
        info!("Output path not specified, using workspace root at {}", workspace_root.display());
        workspace_root.clone()
    };

    let build_files = plan_build_files(&metadata, &workspace_root, &options.target_names)?;
    write_build_files(&output_path, &build_files)
}

/// Computes the set of `BUILD` files to generate from parsed `cargo metadata`.
pub fn plan_build_files(
    metadata: &Metadata,
    workspace_root: &Path,
    target_names: &[String],
) -> Result<Vec<BuildFile>> {
    // The metadata contains unordered lists of all packages in the transitive closure of the
    // workspace. Each package is uniquely identified by its `PackageId` because multiple versions
    // of the same package name may coexist in the graph.
    let mut names: HashMap<&PackageName, Vec<&PackageId>> =
        HashMap::with_capacity(metadata.packages.len());
    let mut packages: HashMap<&PackageId, &Package> =
        HashMap::with_capacity(metadata.packages.len());
    for pkg in &metadata.packages {
        names.entry(&pkg.name).or_default().push(&pkg.id);
        packages.insert(&pkg.id, pkg);
    }
    info!(
        "Extracted package info for {} names identifying {} unique packages.",
        names.len(),
        packages.len()
    );

    let resolve = metadata
        .resolve
        .as_ref()
        .ok_or_else(|| anyhow!("Cargo metadata did not include a resolved dependency graph"))?;
    let nodes: HashMap<&PackageId, &Node> =
        resolve.nodes.iter().map(|node| (&node.id, node)).collect();

    // Uniquely identify each requested root target from its package name.
    let mut working_stack: Vec<&PackageId> = Vec::with_capacity(target_names.len());
    for target_name in target_names {
        let name = PackageName::new(target_name.clone());
        match names.get(&name) {
            Some(list) if list.len() > 1 => {
                bail!("The target name `{name}` is ambiguous.");
            }
            Some(list) => {
                working_stack.push(list[0]);
            }
            None => {
                bail!("The target name `{name}` is not defined.");
            }
        }
    }

    info!("Computing closure of transitive deps from {} roots.", working_stack.len());

    let mut all_targets: HashSet<&PackageId> = HashSet::new();
    let mut local_packages_by_dir: BTreeMap<String, Vec<&PackageId>> = BTreeMap::new();
    let mut local_dir_by_id: HashMap<&PackageId, String> = HashMap::new();
    let mut local_target_count: usize = 0;

    while let Some(id) = working_stack.pop() {
        if !all_targets.insert(id) {
            continue;
        }

        let node = nodes
            .get(id)
            .ok_or_else(|| anyhow!("Package `{id}` missing from cargo resolve graph"))?;
        for dep in &node.deps {
            if is_normal_dep(dep) {
                working_stack.push(&dep.pkg);
            }
        }

        let package = packages[id];
        // Packages inside the Cargo workspace have no external `source` and live under
        // `workspace_root`. Anything outside the workspace is referenced under `//third_party/`.
        if package.source.is_none()
            && let Some(relative_dir) =
                workspace_relative_dir(package.manifest_path.as_std_path(), workspace_root)?
        {
            local_target_count += 1;
            local_dir_by_id.insert(id, relative_dir.clone());
            local_packages_by_dir.entry(relative_dir).or_default().push(id);
        }
    }

    info!(
        "Computed {} total targets, of which {} are in the Cargo workspace.",
        all_targets.len(),
        local_target_count
    );

    let mut build_files: Vec<BuildFile> = Vec::with_capacity(local_packages_by_dir.len());
    for (relative_dir, mut package_ids) in local_packages_by_dir {
        package_ids.sort_by(|a, b| {
            let pkg_a = packages[a];
            let pkg_b = packages[b];
            (pkg_a.name.as_str(), a.repr.as_str()).cmp(&(pkg_b.name.as_str(), b.repr.as_str()))
        });

        let mut targets: Vec<BazelTarget> = Vec::new();
        for pkg_id in package_ids {
            let package = packages[pkg_id];
            let node = nodes[pkg_id];
            let resolved_deps =
                collect_package_deps(node, &relative_dir, &packages, &local_dir_by_id)?;

            let package_targets = build_targets_for_package(package, &resolved_deps)?;
            if package_targets.is_empty() {
                warn!(
                    "Package `{}` at `{}` defines no supported library or binary targets; skipping.",
                    package.name, relative_dir
                );
            } else {
                targets.extend(package_targets);
            }
        }

        if !targets.is_empty() {
            build_files.push(BuildFile { relative_dir, targets });
        }
    }

    Ok(build_files)
}

/// Writes planned `BUILD` files under `output_path`, skipping any that already exist.
pub fn write_build_files(output_path: &Path, build_files: &[BuildFile]) -> Result<()> {
    for build_file in build_files {
        let package_dir = if build_file.relative_dir.is_empty() {
            output_path.to_path_buf()
        } else {
            output_path.join(&build_file.relative_dir)
        };
        let build_path = package_dir.join("BUILD");
        let build_bazel_path = package_dir.join("BUILD.bazel");

        if build_path.exists() {
            warn!("Skipping generation of already existing BUILD file at {}", build_path.display());
            continue;
        }
        if build_bazel_path.exists() {
            warn!(
                "Skipping generation of already existing BUILD file at {}",
                build_bazel_path.display()
            );
            continue;
        }

        fs::create_dir_all(&package_dir).with_context(|| {
            format!("Failed to create directory `{}` for BUILD file", package_dir.display())
        })?;

        info!(
            "Generating {} target(s) in BUILD file at {}",
            build_file.targets.len(),
            build_path.display()
        );
        fs::write(&build_path, build_file.render())
            .with_context(|| format!("Failed to write BUILD file at `{}`", build_path.display()))?;
    }

    Ok(())
}

struct ResolvedDeps {
    aliases: BTreeMap<String, String>,
    proc_macro_deps: BTreeSet<String>,
    deps: BTreeSet<String>,
}

fn is_normal_dep(dep: &NodeDep) -> bool {
    dep.dep_kinds.is_empty() || dep.dep_kinds.iter().any(|info| info.kind == DependencyKind::Normal)
}

/// Returns the forward-slash package directory relative to `workspace_root`, or `None` if
/// `manifest_path` lies outside `workspace_root`.
fn workspace_relative_dir(manifest_path: &Path, workspace_root: &Path) -> Result<Option<String>> {
    let manifest_dir = manifest_path.parent().ok_or_else(|| {
        anyhow!("Manifest path `{}` has no parent directory", manifest_path.display())
    })?;

    let rel_path = match manifest_dir.strip_prefix(workspace_root) {
        Ok(rel) => Some(rel.to_path_buf()),
        Err(_) => {
            if manifest_dir.exists() && workspace_root.exists() {
                let canonical_dir = manifest_dir.canonicalize().with_context(|| {
                    format!(
                        "Failed to canonicalize manifest directory `{}`",
                        manifest_dir.display()
                    )
                })?;
                let canonical_root = workspace_root.canonicalize().with_context(|| {
                    format!("Failed to canonicalize workspace root `{}`", workspace_root.display())
                })?;
                canonical_dir.strip_prefix(&canonical_root).ok().map(Path::to_path_buf)
            } else {
                None
            }
        }
    };

    Ok(rel_path.map(|path| {
        let components: Vec<String> = path
            .components()
            .map(|component| component.as_os_str().to_string_lossy().into_owned())
            .collect();
        components.join("/")
    }))
}

fn library_target(package: &Package) -> Option<&Target> {
    package.targets.iter().find(|target| {
        target.is_proc_macro()
            || target.is_lib()
            || target.is_rlib()
            || target.is_dylib()
            || target.is_cdylib()
            || target.is_staticlib()
    })
}

fn library_rule_kind(target: &Target) -> Option<BazelRuleKind> {
    if target.is_proc_macro() {
        Some(BazelRuleKind::RustProcMacro)
    } else if target.is_lib() || target.is_rlib() {
        Some(BazelRuleKind::RustLibrary)
    } else if target.is_dylib() {
        Some(BazelRuleKind::RustDylibLibrary)
    } else if target.is_cdylib() {
        Some(BazelRuleKind::RustSharedLibrary)
    } else if target.is_staticlib() {
        Some(BazelRuleKind::RustStaticLibrary)
    } else {
        None
    }
}

fn collect_package_deps(
    node: &Node,
    current_dir: &str,
    packages: &HashMap<&PackageId, &Package>,
    local_dir_by_id: &HashMap<&PackageId, String>,
) -> Result<ResolvedDeps> {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut proc_macro_deps: BTreeSet<String> = BTreeSet::new();
    let mut deps: BTreeSet<String> = BTreeSet::new();

    for dep in &node.deps {
        if !is_normal_dep(dep) {
            continue;
        }
        let dep_pkg = packages
            .get(&dep.pkg)
            .ok_or_else(|| anyhow!("Dependency `{}` missing from cargo metadata", dep.pkg))?;

        let label = if let Some(dep_dir) = local_dir_by_id.get(&dep.pkg) {
            format_local_label(current_dir, dep_dir, dep_pkg.name.as_str())
        } else {
            format_external_label(dep_pkg)
        };

        let is_proc_macro = dep_pkg.targets.iter().any(Target::is_proc_macro);
        if is_proc_macro {
            proc_macro_deps.insert(label.clone());
        } else {
            deps.insert(label.clone());
        }

        let default_crate_name = library_target(dep_pkg)
            .map(|target| target.name.as_str())
            .unwrap_or(dep_pkg.name.as_str())
            .replace('-', "_");
        if !dep.name.is_empty() && dep.name != default_crate_name {
            aliases.insert(label, dep.name.clone());
        }
    }

    Ok(ResolvedDeps { aliases, proc_macro_deps, deps })
}

fn format_local_label(current_dir: &str, dep_dir: &str, target_name: &str) -> String {
    if dep_dir == current_dir {
        format!(":{target_name}")
    } else if dep_dir.is_empty() {
        format!("//:{target_name}")
    } else {
        format!("//{dep_dir}:{target_name}")
    }
}

fn bazel_label_sort_key(label: &str) -> (u8, &str) {
    let group = if label.starts_with(':') {
        0
    } else if label.starts_with("//") {
        1
    } else {
        2
    };
    (group, label)
}

fn format_external_label(dep_pkg: &Package) -> String {
    format!("//third_party/{}", dep_pkg.name)
}

fn build_targets_for_package(
    package: &Package,
    resolved_deps: &ResolvedDeps,
) -> Result<Vec<BazelTarget>> {
    let mut targets: Vec<BazelTarget> = Vec::new();
    let mut lib_target_name: Option<String> = None;

    if let Some(lib_target) = library_target(package) {
        let rule_kind = library_rule_kind(lib_target).ok_or_else(|| {
            anyhow!(
                "Unhandled library target kind `{:?}` in package `{}`",
                lib_target.kind,
                package.name
            )
        })?;
        let name = package.name.to_string();
        lib_target_name = Some(name.clone());
        targets.push(BazelTarget {
            rule_kind,
            name,
            aliases: resolved_deps.aliases.clone(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            deps: resolved_deps.deps.clone(),
        });
    }

    let mut bin_targets: Vec<&Target> =
        package.targets.iter().filter(|target| target.is_bin()).collect();
    bin_targets.sort_by(|a, b| a.name.cmp(&b.name));

    for bin_target in bin_targets {
        let name = if lib_target_name.as_deref() == Some(bin_target.name.as_str()) {
            format!("{}_bin", bin_target.name)
        } else {
            bin_target.name.clone()
        };

        let mut bin_deps = resolved_deps.deps.clone();
        if let Some(lib_name) = &lib_target_name {
            bin_deps.insert(format!(":{lib_name}"));
        }

        targets.push(BazelTarget {
            rule_kind: BazelRuleKind::RustBinary,
            name,
            aliases: resolved_deps.aliases.clone(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            deps: bin_deps,
        });
    }

    Ok(targets)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_metadata(json: &str) -> Metadata {
        MetadataCommand::parse(json).expect("synthetic cargo metadata JSON should parse")
    }

    #[test]
    fn external_deps_proc_macros_and_aliases() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "my_crate",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/my_crate#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "my_crate",
                                "src_path": "/ws/crates/my_crate/src/lib.rs",
                                "edition": "2024"
                            },
                            {
                                "kind": ["bin"],
                                "crate_types": ["bin"],
                                "name": "my_crate",
                                "src_path": "/ws/crates/my_crate/src/main.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/my_crate/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "serde",
                        "version": "1.0.229",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.229",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "serde",
                                "src_path": "/vendor/serde/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/serde/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "serde_derive",
                        "version": "1.0.229",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#serde_derive@1.0.229",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["proc-macro"],
                                "crate_types": ["proc-macro"],
                                "name": "serde_derive",
                                "src_path": "/vendor/serde_derive/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/serde_derive/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "tracing-subscriber",
                        "version": "0.3.23",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#tracing-subscriber@0.3.23",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "tracing-subscriber",
                                "src_path": "/vendor/tracing-subscriber/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/tracing-subscriber/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "md-5",
                        "version": "0.10.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "md-5",
                                "src_path": "/vendor/md-5/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/md-5/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "dev-only",
                        "version": "0.1.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#dev-only@0.1.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "dev-only",
                                "src_path": "/vendor/dev-only/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/dev-only/Cargo.toml",
                        "edition": "2021"
                    }
                ],
                "workspace_members": ["path+file:///ws/crates/my_crate#0.1.0"],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/crates/my_crate#0.1.0",
                            "dependencies": [
                                "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.229",
                                "registry+https://github.com/rust-lang/crates.io-index#serde_derive@1.0.229",
                                "registry+https://github.com/rust-lang/crates.io-index#tracing-subscriber@0.3.23",
                                "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.0",
                                "registry+https://github.com/rust-lang/crates.io-index#dev-only@0.1.0"
                            ],
                            "deps": [
                                {
                                    "name": "serde",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.229",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "serde_derive",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#serde_derive@1.0.229",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "tracing_subscriber",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#tracing-subscriber@0.3.23",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "md5",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "dev_only",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#dev-only@0.1.0",
                                    "dep_kinds": [{"kind": "dev", "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.229",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#serde_derive@1.0.229",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#tracing-subscriber@0.3.23",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.0",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#dev-only@0.1.0",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        }
                    ],
                    "root": null
                },
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );

        let build_files =
            plan_build_files(&metadata, Path::new("/ws"), &[String::from("my_crate")])
                .expect("planning BUILD files should succeed");

        assert_eq!(build_files.len(), 1);
        assert_eq!(build_files[0].relative_dir, "crates/my_crate");

        let expected = format!(
            "{BUILD_FILE_HEADER}\n{}",
            r#"load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library")

rust_library(
    name = "my_crate",
    aliases = {
        "//third_party/md-5": "md5",
    },
    proc_macro_deps = [
        "//third_party/serde_derive",
    ],
    deps = [
        "//third_party/md-5",
        "//third_party/serde",
        "//third_party/tracing-subscriber",
    ],
)

rust_binary(
    name = "my_crate_bin",
    aliases = {
        "//third_party/md-5": "md5",
    },
    proc_macro_deps = [
        "//third_party/serde_derive",
    ],
    deps = [
        ":my_crate",
        "//third_party/md-5",
        "//third_party/serde",
        "//third_party/tracing-subscriber",
    ],
)
"#
        );
        assert_eq!(build_files[0].render(), expected);
    }

    #[test]
    fn ambiguous_target_name_returns_error() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "dup",
                        "version": "1.0.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#dup@1.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [],
                        "features": {},
                        "manifest_path": "/vendor/dup-1/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "dup",
                        "version": "2.0.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#dup@2.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [],
                        "features": {},
                        "manifest_path": "/vendor/dup-2/Cargo.toml",
                        "edition": "2021"
                    }
                ],
                "workspace_members": [],
                "resolve": {"nodes": [], "root": null},
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );

        let err = plan_build_files(&metadata, Path::new("/ws"), &[String::from("dup")])
            .expect_err("ambiguous target name should fail");
        assert!(err.to_string().contains("ambiguous"), "unexpected error: {err}");
    }
}
