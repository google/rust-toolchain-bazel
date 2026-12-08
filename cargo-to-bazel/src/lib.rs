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
use std::path::{Component, Path, PathBuf};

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

    fn default_crate_root(self) -> &'static str {
        match self {
            Self::RustBinary => "src/main.rs",
            Self::RustDylibLibrary
            | Self::RustLibrary
            | Self::RustProcMacro
            | Self::RustSharedLibrary
            | Self::RustStaticLibrary => "src/lib.rs",
        }
    }
}

/// A Bazel `glob(...)` specification for a target's `srcs` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrcsGlob {
    pub include: BTreeSet<String>,
    pub exclude: BTreeSet<String>,
}

/// A single Bazel target declaration to emit into a `BUILD` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelTarget {
    pub rule_kind: BazelRuleKind,
    pub name: String,
    pub srcs: SrcsGlob,
    pub aliases: BTreeMap<String, String>,
    pub crate_root: Option<String>,
    pub edition: String,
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
            write_srcs_glob(&mut out, &target.srcs);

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

            if let Some(crate_root) = &target.crate_root {
                writeln!(&mut out, "    crate_root = \"{crate_root}\",")
                    .expect("writing to String cannot fail");
            }

            writeln!(&mut out, "    edition = \"{}\",", target.edition)
                .expect("writing to String cannot fail");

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

fn write_srcs_glob(out: &mut String, srcs: &SrcsGlob) {
    if srcs.include.is_empty() {
        out.push_str("    srcs = [],\n");
        return;
    }

    if srcs.exclude.is_empty() {
        if srcs.include.len() == 1 {
            let pattern = srcs.include.iter().next().expect("checked non-empty");
            writeln!(out, "    srcs = glob([\"{pattern}\"]),")
                .expect("writing to String cannot fail");
        } else {
            out.push_str("    srcs = glob([\n");
            for pattern in &srcs.include {
                writeln!(out, "        \"{pattern}\",").expect("writing to String cannot fail");
            }
            out.push_str("    ]),\n");
        }
        return;
    }

    out.push_str("    srcs = glob(\n");
    if srcs.include.len() == 1 {
        let pattern = srcs.include.iter().next().expect("checked non-empty");
        writeln!(out, "        include = [\"{pattern}\"],").expect("writing to String cannot fail");
    } else {
        out.push_str("        include = [\n");
        for pattern in &srcs.include {
            writeln!(out, "            \"{pattern}\",").expect("writing to String cannot fail");
        }
        out.push_str("        ],\n");
    }
    out.push_str("        exclude = [\n");
    for pattern in &srcs.exclude {
        writeln!(out, "            \"{pattern}\",").expect("writing to String cannot fail");
    }
    out.push_str("        ],\n");
    out.push_str("    ),\n");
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

            targets.extend(build_targets_for_package(package, &relative_dir, &resolved_deps)?);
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
    relative_path_within(manifest_dir, workspace_root)
}

/// Returns the forward-slash path of `path` relative to `base`, or `None` if `path` lies outside
/// `base`.
fn relative_path_within(path: &Path, base: &Path) -> Result<Option<String>> {
    let has_parent_dir = path.components().any(|c| matches!(c, Component::ParentDir))
        || base.components().any(|c| matches!(c, Component::ParentDir));

    if has_parent_dir && path.exists() && base.exists() {
        return Ok(strip_canonical_prefix(path, base)?
            .as_deref()
            .and_then(format_relative_components));
    }

    let normalized_path = normalize_lexical(path);
    let normalized_base = normalize_lexical(base);
    if let Ok(rel) = normalized_path.strip_prefix(&normalized_base)
        && let Some(rel_str) = format_relative_components(rel)
    {
        return Ok(Some(rel_str));
    }

    if path.exists() && base.exists() {
        return Ok(strip_canonical_prefix(path, base)?
            .as_deref()
            .and_then(format_relative_components));
    }

    Ok(None)
}

fn format_relative_components(rel_path: &Path) -> Option<String> {
    let mut components: Vec<String> = Vec::new();
    for component in rel_path.components() {
        match component {
            Component::Normal(part) => components.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(components.join("/"))
}

fn strip_canonical_prefix(path: &Path, base: &Path) -> Result<Option<PathBuf>> {
    let canonical_path = path
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize path `{}`", path.display()))?;
    let canonical_base = base
        .canonicalize()
        .with_context(|| format!("Failed to canonicalize directory `{}`", base.display()))?;
    Ok(canonical_path.strip_prefix(&canonical_base).ok().map(Path::to_path_buf))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut components: Vec<Component<'_>> = Vec::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => match components.last() {
                Some(Component::Normal(_)) => {
                    components.pop();
                }
                Some(Component::RootDir) => {}
                Some(Component::Prefix(_) | Component::ParentDir) | None => {
                    components.push(Component::ParentDir);
                }
                Some(Component::CurDir) => unreachable!("CurDir is never pushed"),
            },
            other => components.push(other),
        }
    }
    components.into_iter().collect()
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

fn is_in_dir(path: &str, dir: &str) -> bool {
    dir.is_empty() || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

fn target_srcs_glob<'a>(
    rel_src_path: &str,
    all_target_srcs: impl IntoIterator<Item = &'a str>,
) -> SrcsGlob {
    let src_dir = rel_src_path.rsplit_once('/').map_or("", |(dir, _)| dir);
    let include_pattern =
        if src_dir.is_empty() { String::from("**/*.rs") } else { format!("{src_dir}/**/*.rs") };

    let mut exclude = BTreeSet::new();
    for other_rel in all_target_srcs {
        if other_rel == rel_src_path || !is_in_dir(other_rel, src_dir) {
            continue;
        }
        if is_in_dir(other_rel, "src/bin") && !is_in_dir(rel_src_path, "src/bin") {
            exclude.insert(String::from("src/bin/**"));
        } else {
            exclude.insert(other_rel.to_owned());
        }
    }

    SrcsGlob { include: BTreeSet::from([include_pattern]), exclude }
}

fn non_standard_crate_root(rule_kind: BazelRuleKind, rel_src_path: &str) -> Option<String> {
    (rel_src_path != rule_kind.default_crate_root()).then(|| rel_src_path.to_owned())
}

fn build_targets_for_package(
    package: &Package,
    relative_dir: &str,
    resolved_deps: &ResolvedDeps,
) -> Result<Vec<BazelTarget>> {
    let lib_target = library_target(package);
    let mut bin_targets: Vec<&Target> =
        package.targets.iter().filter(|target| target.is_bin()).collect();
    if lib_target.is_none() && bin_targets.is_empty() {
        warn!(
            "Package `{}` at `{}` defines no supported library or binary targets; skipping.",
            package.name, relative_dir
        );
        return Ok(Vec::new());
    }
    bin_targets.sort_by(|a, b| a.name.cmp(&b.name));

    let package_dir = package.manifest_path.as_std_path().parent().ok_or_else(|| {
        anyhow!("Manifest path `{}` has no parent directory", package.manifest_path)
    })?;

    let mut target_srcs_by_path: HashMap<&Path, String> =
        HashMap::with_capacity(package.targets.len());
    for target in &package.targets {
        let src_path = target.src_path.as_std_path();
        if let Some(rel_src) = relative_path_within(src_path, package_dir)? {
            if rel_src.is_empty() {
                bail!(
                    "Target `{}` in package `{}` has source path `{}` equal to package directory `{}`",
                    target.name,
                    package.name,
                    target.src_path,
                    package_dir.display()
                );
            }
            target_srcs_by_path.insert(src_path, rel_src);
        }
    }

    let mut targets: Vec<BazelTarget> = Vec::new();
    let mut lib_target_name: Option<String> = None;

    if let Some(lib_target) = lib_target {
        let rule_kind = library_rule_kind(lib_target).ok_or_else(|| {
            anyhow!(
                "Unhandled library target kind `{:?}` in package `{}`",
                lib_target.kind,
                package.name
            )
        })?;
        // Skip the whole package so a sibling binary cannot hijack the library's label or drop
        // its implicit library dependency; a manual overlay BUILD file must define this package.
        let Some(rel_src) = target_srcs_by_path.get(lib_target.src_path.as_std_path()) else {
            warn!(
                "Skipping package `{}` at `{}`: target `{}` has source path `{}` outside package directory `{}` (provide a manual BUILD file).",
                package.name,
                relative_dir,
                lib_target.name,
                lib_target.src_path,
                package_dir.display()
            );
            return Ok(Vec::new());
        };
        let name = package.name.to_string();
        lib_target_name = Some(name.clone());
        targets.push(BazelTarget {
            rule_kind,
            name,
            srcs: target_srcs_glob(rel_src, target_srcs_by_path.values().map(String::as_str)),
            aliases: resolved_deps.aliases.clone(),
            crate_root: non_standard_crate_root(rule_kind, rel_src),
            edition: lib_target.edition.as_str().to_owned(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            deps: resolved_deps.deps.clone(),
        });
    }

    for bin_target in bin_targets {
        let Some(rel_src) = target_srcs_by_path.get(bin_target.src_path.as_std_path()) else {
            warn!(
                "Skipping package `{}` at `{}`: binary target `{}` has source path `{}` outside package directory `{}` (provide a manual BUILD file).",
                package.name,
                relative_dir,
                bin_target.name,
                bin_target.src_path,
                package_dir.display()
            );
            return Ok(Vec::new());
        };

        let name = if lib_target_name.as_deref() == Some(bin_target.name.as_str()) {
            format!("{}_bin", bin_target.name)
        } else {
            bin_target.name.clone()
        };

        let mut bin_deps = resolved_deps.deps.clone();
        if let Some(lib_name) = &lib_target_name {
            bin_deps.insert(format!(":{lib_name}"));
        }

        let rule_kind = BazelRuleKind::RustBinary;
        targets.push(BazelTarget {
            rule_kind,
            name,
            srcs: target_srcs_glob(rel_src, target_srcs_by_path.values().map(String::as_str)),
            aliases: resolved_deps.aliases.clone(),
            crate_root: non_standard_crate_root(rule_kind, rel_src),
            edition: bin_target.edition.as_str().to_owned(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            deps: bin_deps,
        });
    }

    Ok(targets)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::{env, process};

    use super::*;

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
    srcs = glob(
        include = ["src/**/*.rs"],
        exclude = [
            "src/main.rs",
        ],
    ),
    aliases = {
        "//third_party/md-5": "md5",
    },
    edition = "2024",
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
    srcs = glob(
        include = ["src/**/*.rs"],
        exclude = [
            "src/lib.rs",
        ],
    ),
    aliases = {
        "//third_party/md-5": "md5",
    },
    edition = "2024",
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

    #[test]
    fn non_standard_crate_roots_and_per_target_editions() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "root_lib",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/root_lib#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "root_lib",
                                "src_path": "/ws/crates/root_lib/lib.rs",
                                "edition": "2021"
                            },
                            {
                                "kind": ["custom-build"],
                                "crate_types": ["bin"],
                                "name": "build-script-build",
                                "src_path": "/ws/crates/root_lib/build.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/root_lib/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "multi_bin",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/multi_bin#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "multi_bin",
                                "src_path": "/ws/crates/multi_bin/src/lib.rs",
                                "edition": "2024"
                            },
                            {
                                "kind": ["bin"],
                                "crate_types": ["bin"],
                                "name": "alpha",
                                "src_path": "/ws/crates/multi_bin/src/bin/alpha.rs",
                                "edition": "2021"
                            },
                            {
                                "kind": ["bin"],
                                "crate_types": ["bin"],
                                "name": "beta",
                                "src_path": "/ws/crates/multi_bin/src/bin/beta/main.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/multi_bin/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "custom_dir",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/custom_dir#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "custom_dir",
                                "src_path": "/ws/crates/custom_dir/custom/entry.rs",
                                "edition": "2018"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/custom_dir/Cargo.toml",
                        "edition": "2018"
                    }
                ],
                "workspace_members": [
                    "path+file:///ws/crates/root_lib#0.1.0",
                    "path+file:///ws/crates/multi_bin#0.1.0",
                    "path+file:///ws/crates/custom_dir#0.1.0"
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/crates/root_lib#0.1.0",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/crates/multi_bin#0.1.0",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/crates/custom_dir#0.1.0",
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

        let build_files = plan_build_files(
            &metadata,
            Path::new("/ws"),
            &[String::from("root_lib"), String::from("multi_bin"), String::from("custom_dir")],
        )
        .expect("planning BUILD files should succeed");

        assert_eq!(build_files.len(), 3);
        assert_eq!(build_files[0].relative_dir, "crates/custom_dir");
        assert_eq!(
            build_files[0].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "custom_dir",
    srcs = glob(["custom/**/*.rs"]),
    crate_root = "custom/entry.rs",
    edition = "2018",
)
"#
            )
        );

        assert_eq!(build_files[1].relative_dir, "crates/multi_bin");
        assert_eq!(
            build_files[1].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_binary", "rust_library")

rust_library(
    name = "multi_bin",
    srcs = glob(
        include = ["src/**/*.rs"],
        exclude = [
            "src/bin/**",
        ],
    ),
    edition = "2024",
)

rust_binary(
    name = "alpha",
    srcs = glob(
        include = ["src/bin/**/*.rs"],
        exclude = [
            "src/bin/beta/main.rs",
        ],
    ),
    crate_root = "src/bin/alpha.rs",
    edition = "2021",
    deps = [
        ":multi_bin",
    ],
)

rust_binary(
    name = "beta",
    srcs = glob(["src/bin/beta/**/*.rs"]),
    crate_root = "src/bin/beta/main.rs",
    edition = "2024",
    deps = [
        ":multi_bin",
    ],
)
"#
            )
        );

        assert_eq!(build_files[2].relative_dir, "crates/root_lib");
        assert_eq!(
            build_files[2].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "root_lib",
    srcs = glob(
        include = ["**/*.rs"],
        exclude = [
            "build.rs",
        ],
    ),
    crate_root = "lib.rs",
    edition = "2021",
)
"#
            )
        );
    }

    #[test]
    fn out_of_package_src_path_is_skipped_without_breaking_dependents() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "consumer",
                        "version": "0.1.0",
                        "id": "path+file:///ws/compiler/consumer#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "consumer",
                                "src_path": "/ws/compiler/consumer/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/compiler/consumer/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "bridge",
                        "version": "0.1.0",
                        "id": "path+file:///ws/compiler/bridge#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "bridge",
                                "src_path": "/ws/compiler/bridge/../../library/bridge/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/compiler/bridge/Cargo.toml",
                        "edition": "2024"
                    }
                ],
                "workspace_members": [
                    "path+file:///ws/compiler/consumer#0.1.0",
                    "path+file:///ws/compiler/bridge#0.1.0"
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/compiler/consumer#0.1.0",
                            "dependencies": ["path+file:///ws/compiler/bridge#0.1.0"],
                            "deps": [
                                {
                                    "name": "bridge",
                                    "pkg": "path+file:///ws/compiler/bridge#0.1.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/compiler/bridge#0.1.0",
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
            plan_build_files(&metadata, Path::new("/ws"), &[String::from("consumer")])
                .expect("planning BUILD files should succeed");

        assert_eq!(build_files.len(), 1);
        assert_eq!(build_files[0].relative_dir, "compiler/consumer");
        assert_eq!(
            build_files[0].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "consumer",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    deps = [
        "//compiler/bridge:bridge",
    ],
)
"#
            )
        );
    }

    #[test]
    fn mixed_out_of_package_targets_skip_entire_package() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "consumer",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/consumer#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "consumer",
                                "src_path": "/ws/crates/consumer/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/consumer/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "ext_lib",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/ext_lib#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "ext_lib",
                                "src_path": "/ws/shared/lib.rs",
                                "edition": "2024"
                            },
                            {
                                "kind": ["bin"],
                                "crate_types": ["bin"],
                                "name": "ext_lib",
                                "src_path": "/ws/crates/ext_lib/src/main.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/ext_lib/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "ext_bin",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/ext_bin#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "ext_bin",
                                "src_path": "/ws/crates/ext_bin/src/lib.rs",
                                "edition": "2024"
                            },
                            {
                                "kind": ["bin"],
                                "crate_types": ["bin"],
                                "name": "tool",
                                "src_path": "/ws/shared/tool.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/ext_bin/Cargo.toml",
                        "edition": "2024"
                    }
                ],
                "workspace_members": [
                    "path+file:///ws/crates/consumer#0.1.0",
                    "path+file:///ws/crates/ext_lib#0.1.0",
                    "path+file:///ws/crates/ext_bin#0.1.0"
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/crates/consumer#0.1.0",
                            "dependencies": [
                                "path+file:///ws/crates/ext_lib#0.1.0",
                                "path+file:///ws/crates/ext_bin#0.1.0"
                            ],
                            "deps": [
                                {
                                    "name": "ext_lib",
                                    "pkg": "path+file:///ws/crates/ext_lib#0.1.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "ext_bin",
                                    "pkg": "path+file:///ws/crates/ext_bin#0.1.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/crates/ext_lib#0.1.0",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/crates/ext_bin#0.1.0",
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
            plan_build_files(&metadata, Path::new("/ws"), &[String::from("consumer")])
                .expect("planning BUILD files should succeed");

        assert_eq!(build_files.len(), 1);
        assert_eq!(build_files[0].relative_dir, "crates/consumer");
        assert_eq!(
            build_files[0].targets[0].deps,
            BTreeSet::from([
                String::from("//crates/ext_bin:ext_bin"),
                String::from("//crates/ext_lib:ext_lib"),
            ])
        );
    }

    #[test]
    fn src_path_equal_to_package_dir_returns_error() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "bad_src",
                        "version": "0.1.0",
                        "id": "path+file:///ws/crates/bad_src#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "bad_src",
                                "src_path": "/ws/crates/bad_src",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/crates/bad_src/Cargo.toml",
                        "edition": "2024"
                    }
                ],
                "workspace_members": ["path+file:///ws/crates/bad_src#0.1.0"],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/crates/bad_src#0.1.0",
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

        let err = plan_build_files(&metadata, Path::new("/ws"), &[String::from("bad_src")])
            .expect_err("src_path equal to package directory should fail");
        assert!(err.to_string().contains("equal to package directory"), "unexpected error: {err}");
    }

    #[test]
    fn render_srcs_glob_variants() {
        let make_target = |name: &str, srcs: SrcsGlob| BazelTarget {
            rule_kind: BazelRuleKind::RustLibrary,
            name: String::from(name),
            srcs,
            aliases: BTreeMap::new(),
            crate_root: None,
            edition: String::from("2024"),
            proc_macro_deps: BTreeSet::new(),
            deps: BTreeSet::new(),
        };

        let build_file = BuildFile {
            relative_dir: String::from("crates/demo"),
            targets: vec![
                make_target(
                    "empty",
                    SrcsGlob { include: BTreeSet::new(), exclude: BTreeSet::new() },
                ),
                make_target(
                    "multi_include",
                    SrcsGlob {
                        include: BTreeSet::from([
                            String::from("a/**/*.rs"),
                            String::from("b/**/*.rs"),
                        ]),
                        exclude: BTreeSet::new(),
                    },
                ),
                make_target(
                    "multi_include_exclude",
                    SrcsGlob {
                        include: BTreeSet::from([
                            String::from("a/**/*.rs"),
                            String::from("b/**/*.rs"),
                        ]),
                        exclude: BTreeSet::from([
                            String::from("a/main.rs"),
                            String::from("b/bin/**"),
                        ]),
                    },
                ),
            ],
        };

        assert_eq!(
            build_file.render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")

rust_library(
    name = "empty",
    srcs = [],
    edition = "2024",
)

rust_library(
    name = "multi_include",
    srcs = glob([
        "a/**/*.rs",
        "b/**/*.rs",
    ]),
    edition = "2024",
)

rust_library(
    name = "multi_include_exclude",
    srcs = glob(
        include = [
            "a/**/*.rs",
            "b/**/*.rs",
        ],
        exclude = [
            "a/main.rs",
            "b/bin/**",
        ],
    ),
    edition = "2024",
)
"#
            )
        );
    }

    #[test]
    fn target_srcs_glob_respects_directory_boundaries() {
        assert!(!is_in_dir("src_extra/main.rs", "src"));
        assert!(!is_in_dir("src/bin.rs", "src/bin"));
        assert!(!is_in_dir("src/bin_extra/main.rs", "src/bin"));
        assert!(is_in_dir("src/bin/tool.rs", "src/bin"));

        let glob = target_srcs_glob(
            "src/lib.rs",
            ["src/lib.rs", "src/bin.rs", "src/bin_extra/main.rs", "src_extra/main.rs", "build.rs"],
        );
        assert_eq!(glob.include, BTreeSet::from([String::from("src/**/*.rs")]));
        assert_eq!(
            glob.exclude,
            BTreeSet::from([String::from("src/bin.rs"), String::from("src/bin_extra/main.rs")])
        );
    }

    #[test]
    fn relative_path_within_handles_lexical_and_filesystem_paths() {
        assert_eq!(
            relative_path_within(Path::new("/ws/pkg/./sub/../src/lib.rs"), Path::new("/ws/pkg"))
                .unwrap(),
            Some(String::from("src/lib.rs"))
        );
        assert_eq!(
            relative_path_within(Path::new("/ws/pkg"), Path::new("/ws/pkg")).unwrap(),
            Some(String::new())
        );
        assert_eq!(
            relative_path_within(Path::new("../outside/lib.rs"), Path::new(".")).unwrap(),
            None
        );
        assert_eq!(
            relative_path_within(Path::new("/../outside/lib.rs"), Path::new("/ws")).unwrap(),
            None
        );

        let cwd = env::current_dir().unwrap();
        assert_eq!(relative_path_within(&cwd, Path::new(".")).unwrap(), Some(String::new()));
        assert_eq!(
            relative_path_within(Path::new("src/lib.rs"), Path::new(".")).unwrap(),
            Some(String::from("src/lib.rs"))
        );
        assert_eq!(
            relative_path_within(Path::new("/nonexistent/outside/lib.rs"), Path::new(".")).unwrap(),
            None
        );

        let temp = TempDir::new("cargo-to-bazel-relpath");
        let pkg_dir = temp.path().join("pkg");
        let pkg_src = pkg_dir.join("src");
        let outside_dir = temp.path().join("outside");
        fs::create_dir_all(&pkg_src).unwrap();
        fs::create_dir_all(&outside_dir).unwrap();
        fs::write(pkg_src.join("lib.rs"), "").unwrap();
        fs::write(outside_dir.join("lib.rs"), "").unwrap();

        assert_eq!(
            relative_path_within(&pkg_dir.join("src/../src/lib.rs"), &pkg_dir).unwrap(),
            Some(String::from("src/lib.rs"))
        );
        assert_eq!(
            relative_path_within(&pkg_dir.join("../outside/lib.rs"), &pkg_dir).unwrap(),
            None
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;

            // Symlinked base directory exercises the canonicalization fallback.
            let pkg_link = temp.path().join("pkg_link");
            symlink(&pkg_dir, &pkg_link).unwrap();
            assert_eq!(
                relative_path_within(&pkg_src.join("lib.rs"), &pkg_link).unwrap(),
                Some(String::from("src/lib.rs"))
            );

            // Symlink followed by `..` resolving outside `pkg_dir` must not be collapsed lexically.
            let outside_sub = outside_dir.join("sub");
            fs::create_dir_all(&outside_sub).unwrap();
            let escape_link = pkg_dir.join("escape");
            symlink(&outside_sub, &escape_link).unwrap();
            assert_eq!(
                relative_path_within(&escape_link.join("../lib.rs"), &pkg_dir).unwrap(),
                None
            );
        }
    }
}
