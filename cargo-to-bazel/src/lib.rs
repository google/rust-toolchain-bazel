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
    /// Whether to pass `--locked` to `cargo metadata`.
    pub locked: bool,
    /// Optional `crate_universe` `.bzl` label (for example `@rust_toolchain_crates//:crates.bzl`)
    /// providing `all_crate_deps` and `aliases` for external dependencies. When omitted, external
    /// dependencies are emitted as `//third_party/<package-name>`.
    pub crates_bzl: Option<String>,
    /// Optional `default_visibility` label emitted in a `package(...)` declaration.
    pub default_visibility: Option<String>,
    /// Extra `rustc_flags` emitted on every generated target, in order.
    pub rustc_flags: Vec<String>,
    /// Extra `rustc_env` key/value pairs emitted on every generated target.
    pub rustc_env: BTreeMap<String, String>,
    /// Extra `compile_data` labels keyed by Cargo package name.
    pub compile_data: BTreeMap<String, BTreeSet<String>>,
}

/// Planning options controlling how parsed Cargo metadata is converted into `BUILD` files.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// Optional `crate_universe` `.bzl` label providing `all_crate_deps` and `aliases`.
    pub crates_bzl: Option<String>,
    /// Optional `default_visibility` label emitted in a `package(...)` declaration.
    pub default_visibility: Option<String>,
    /// Extra `rustc_flags` emitted on every generated target, in order.
    pub rustc_flags: Vec<String>,
    /// Extra `rustc_env` key/value pairs emitted on every generated target.
    pub rustc_env: BTreeMap<String, String>,
    /// Extra `compile_data` labels keyed by Cargo package name.
    pub compile_data: BTreeMap<String, BTreeSet<String>>,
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

/// Flags indicating which `crate_universe` macro calls a target needs for external dependencies.
///
/// External proc-macro aliases are intentionally omitted here because `rules_rust` 0.75.0
/// populates `_PROC_MACRO_ALIASES` from `proc-macro-dev` rather than `proc-macro`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExternalDeps {
    pub normal: bool,
    pub proc_macro: bool,
    pub normal_aliases: bool,
}

impl ExternalDeps {
    fn has_deps(self) -> bool {
        self.normal || self.proc_macro
    }

    fn has_aliases(self) -> bool {
        self.normal_aliases
    }

    fn aliases_expr(self) -> Option<&'static str> {
        self.normal_aliases.then_some("aliases(normal = True)")
    }
}

/// A single Bazel target declaration to emit into a `BUILD` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BazelTarget {
    pub rule_kind: BazelRuleKind,
    pub name: String,
    pub srcs: SrcsGlob,
    pub aliases: BTreeMap<String, String>,
    pub compile_data: BTreeSet<String>,
    pub crate_features: BTreeSet<String>,
    pub crate_root: Option<String>,
    pub edition: String,
    pub proc_macro_deps: BTreeSet<String>,
    pub rustc_env: BTreeMap<String, String>,
    pub rustc_flags: Vec<String>,
    pub deps: BTreeSet<String>,
    pub external_deps: ExternalDeps,
}

/// A planned `BUILD` file at a workspace-relative directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildFile {
    /// Forward-slash path relative to the workspace root, or empty string for the root package.
    pub relative_dir: String,
    /// Optional `crate_universe` `.bzl` label loaded when targets carry `external_deps`.
    pub crates_bzl: Option<String>,
    /// Optional `default_visibility` label emitted via `package(default_visibility = [...])`.
    pub default_visibility: Option<String>,
    pub targets: Vec<BazelTarget>,
}

impl BuildFile {
    /// Renders this `BUILD` file into Starlark source text.
    ///
    /// # Panics
    ///
    /// Panics if any target in `self.targets` sets a flag on `external_deps` while
    /// `self.crates_bzl` is `None`.
    pub fn render(&self) -> String {
        let mut out = String::from(BUILD_FILE_HEADER);
        out.push('\n');

        let mut loads: BTreeMap<&str, BTreeSet<&'static str>> = BTreeMap::new();
        let mut needs_aliases = false;
        let mut needs_all_crate_deps = false;
        for target in &self.targets {
            loads
                .entry("@rules_rust//rust:defs.bzl")
                .or_default()
                .insert(target.rule_kind.rule_name());
            needs_aliases |= target.external_deps.has_aliases();
            needs_all_crate_deps |= target.external_deps.has_deps();
        }
        if needs_aliases || needs_all_crate_deps {
            let crates_bzl = self
                .crates_bzl
                .as_deref()
                .expect("BuildFile.crates_bzl must be set when any target has external_deps");
            let symbols = loads.entry(crates_bzl).or_default();
            if needs_aliases {
                symbols.insert("aliases");
            }
            if needs_all_crate_deps {
                symbols.insert("all_crate_deps");
            }
        }

        let mut sorted_loads: Vec<(&str, BTreeSet<&'static str>)> = loads.into_iter().collect();
        sorted_loads.sort_by_key(|(label, _)| buildifier_load_sort_key(label));
        for (label, symbols) in &sorted_loads {
            out.push_str("load(");
            write_starlark_string(&mut out, label);
            for symbol in symbols {
                out.push_str(", ");
                write_starlark_string(&mut out, symbol);
            }
            out.push_str(")\n");
        }

        if let Some(visibility) = &self.default_visibility {
            out.push_str("\npackage(default_visibility = [");
            write_starlark_string(&mut out, visibility);
            out.push_str("])\n");
        }

        for target in &self.targets {
            out.push('\n');
            writeln!(&mut out, "{}(", target.rule_kind.rule_name())
                .expect("writing to String cannot fail");
            out.push_str("    name = ");
            write_starlark_string(&mut out, &target.name);
            out.push_str(",\n");
            write_srcs_glob(&mut out, &target.srcs);

            write_aliases(&mut out, &target.aliases, target.external_deps.aliases_expr());
            write_label_list(&mut out, "compile_data", &target.compile_data, None);
            write_string_list(&mut out, "crate_features", target.crate_features.iter());

            if let Some(crate_root) = &target.crate_root {
                out.push_str("    crate_root = ");
                write_starlark_string(&mut out, crate_root);
                out.push_str(",\n");
            }

            out.push_str("    edition = ");
            write_starlark_string(&mut out, &target.edition);
            out.push_str(",\n");

            let proc_macro_suffix =
                target.external_deps.proc_macro.then_some("all_crate_deps(proc_macro = True)");
            write_label_list(
                &mut out,
                "proc_macro_deps",
                &target.proc_macro_deps,
                proc_macro_suffix,
            );

            if !target.rustc_env.is_empty() {
                out.push_str("    rustc_env = {\n");
                for (key, value) in &target.rustc_env {
                    out.push_str("        ");
                    write_starlark_string(&mut out, key);
                    out.push_str(": ");
                    write_starlark_string(&mut out, value);
                    out.push_str(",\n");
                }
                out.push_str("    },\n");
            }

            write_string_list(&mut out, "rustc_flags", target.rustc_flags.iter());

            let deps_suffix =
                target.external_deps.normal.then_some("all_crate_deps(normal = True)");
            write_label_list(&mut out, "deps", &target.deps, deps_suffix);

            out.push_str(")\n");
        }

        out
    }
}

fn write_starlark_string(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c.is_control() => {
                // Bazel's Starlark lexer rejects `\xHH` and `\uHHHH`, but decodes
                // 3-digit octal byte escapes (`\000`..`\377`) as raw UTF-8 bytes.
                let mut buf = [0u8; 4];
                for &byte in c.encode_utf8(&mut buf).as_bytes() {
                    write!(out, "\\{byte:03o}").expect("writing to String cannot fail");
                }
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_aliases(
    out: &mut String,
    aliases: &BTreeMap<String, String>,
    external_expr: Option<&str>,
) {
    if aliases.is_empty() {
        if let Some(expr) = external_expr {
            writeln!(out, "    aliases = {expr},").expect("writing to String cannot fail");
        }
        return;
    }

    out.push_str("    aliases = {\n");
    let mut sorted: Vec<(&String, &String)> = aliases.iter().collect();
    sorted.sort_by_key(|(label, _)| bazel_label_sort_key(label));
    for (label, alias_name) in sorted {
        out.push_str("        ");
        write_starlark_string(out, label);
        out.push_str(": ");
        write_starlark_string(out, alias_name);
        out.push_str(",\n");
    }
    if let Some(expr) = external_expr {
        // Bazel Starlark supports `|` for both `dict | dict` and `dict | select(dict)`.
        writeln!(out, "    }} | {expr},").expect("writing to String cannot fail");
    } else {
        out.push_str("    },\n");
    }
}

fn write_label_list(
    out: &mut String,
    attr_name: &str,
    labels: &BTreeSet<String>,
    external_expr: Option<&str>,
) {
    if labels.is_empty() {
        if let Some(expr) = external_expr {
            writeln!(out, "    {attr_name} = {expr},").expect("writing to String cannot fail");
        }
        return;
    }

    writeln!(out, "    {attr_name} = [").expect("writing to String cannot fail");
    let mut sorted: Vec<&String> = labels.iter().collect();
    sorted.sort_by_key(|label| bazel_label_sort_key(label));
    for label in sorted {
        out.push_str("        ");
        write_starlark_string(out, label);
        out.push_str(",\n");
    }
    if let Some(expr) = external_expr {
        writeln!(out, "    ] + {expr},").expect("writing to String cannot fail");
    } else {
        out.push_str("    ],\n");
    }
}

fn write_string_list<'a>(
    out: &mut String,
    attr_name: &str,
    values: impl IntoIterator<Item = &'a String>,
) {
    let mut iter = values.into_iter().peekable();
    if iter.peek().is_none() {
        return;
    }
    writeln!(out, "    {attr_name} = [").expect("writing to String cannot fail");
    for value in iter {
        out.push_str("        ");
        write_starlark_string(out, value);
        out.push_str(",\n");
    }
    out.push_str("    ],\n");
}

fn write_srcs_glob(out: &mut String, srcs: &SrcsGlob) {
    if srcs.include.is_empty() {
        out.push_str("    srcs = [],\n");
        return;
    }

    if srcs.exclude.is_empty() {
        if srcs.include.len() == 1 {
            let pattern = srcs.include.iter().next().expect("checked non-empty");
            out.push_str("    srcs = glob([");
            write_starlark_string(out, pattern);
            out.push_str("]),\n");
        } else {
            out.push_str("    srcs = glob([\n");
            for pattern in &srcs.include {
                out.push_str("        ");
                write_starlark_string(out, pattern);
                out.push_str(",\n");
            }
            out.push_str("    ]),\n");
        }
        return;
    }

    out.push_str("    srcs = glob(\n");
    if srcs.include.len() == 1 {
        let pattern = srcs.include.iter().next().expect("checked non-empty");
        out.push_str("        include = [");
        write_starlark_string(out, pattern);
        out.push_str("],\n");
    } else {
        out.push_str("        include = [\n");
        for pattern in &srcs.include {
            out.push_str("            ");
            write_starlark_string(out, pattern);
            out.push_str(",\n");
        }
        out.push_str("        ],\n");
    }
    out.push_str("        exclude = [\n");
    for pattern in &srcs.exclude {
        out.push_str("            ");
        write_starlark_string(out, pattern);
        out.push_str(",\n");
    }
    out.push_str("        ],\n");
    out.push_str("    ),\n");
}

fn validate_label_option(name: &str, value: &str) -> Result<()> {
    if value.is_empty() || value.chars().any(|c| c.is_whitespace() || c.is_control()) {
        bail!(
            "Invalid {name} value `{value}`: must be non-empty without whitespace or control characters."
        );
    }
    Ok(())
}

fn validate_bazel_label_option(name: &str, value: &str) -> Result<()> {
    validate_label_option(name, value)?;
    if !(value.starts_with('@') || value.starts_with("//") || value.starts_with(':')) {
        bail!("Invalid {name} value `{value}`: must start with `@`, `//`, or `:`.");
    }
    Ok(())
}

fn validate_plan_options(options: &PlanOptions) -> Result<()> {
    if let Some(crates_bzl) = &options.crates_bzl {
        validate_bazel_label_option("crates_bzl", crates_bzl)?;
    }
    if let Some(visibility) = &options.default_visibility {
        validate_bazel_label_option("default_visibility", visibility)?;
    }
    for flag in &options.rustc_flags {
        if flag.is_empty() || flag.contains('\0') {
            bail!("Invalid rustc_flag `{flag}`: must be non-empty and contain no NUL bytes.");
        }
    }
    for (key, value) in &options.rustc_env {
        if key.is_empty() || key.chars().any(|c| c == '=' || c.is_whitespace() || c.is_control()) {
            bail!(
                "Invalid rustc_env key `{key}`: must be non-empty and contain no `=`, whitespace, or control characters."
            );
        }
        if value.contains('\0') {
            bail!("Invalid rustc_env value for `{key}`: must contain no NUL bytes.");
        }
    }
    for (pkg, labels) in &options.compile_data {
        validate_label_option("compile_data package name", pkg)?;
        for label in labels {
            validate_label_option("compile_data label", label)?;
        }
    }
    Ok(())
}

/// Runs `cargo metadata` on `options.crate_path` and writes generated `BUILD` files.
pub fn generate_build_files(options: &Options) -> Result<()> {
    let plan_options = PlanOptions {
        crates_bzl: options.crates_bzl.clone(),
        default_visibility: options.default_visibility.clone(),
        rustc_flags: options.rustc_flags.clone(),
        rustc_env: options.rustc_env.clone(),
        compile_data: options.compile_data.clone(),
    };
    validate_plan_options(&plan_options)?;

    info!("Loading metadata from `{}`.", options.crate_path.display());
    let mut cmd = MetadataCommand::new();
    cmd.manifest_path(&options.crate_path);
    if options.locked {
        cmd.other_options(vec![String::from("--locked")]);
    }
    let metadata = cmd.exec().with_context(|| {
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

    let build_files = plan_build_files_with_options(
        &metadata,
        &workspace_root,
        &options.target_names,
        &plan_options,
    )?;
    write_build_files(&output_path, &build_files)
}

/// Computes the set of `BUILD` files to generate from parsed `cargo metadata`.
pub fn plan_build_files(
    metadata: &Metadata,
    workspace_root: &Path,
    target_names: &[String],
) -> Result<Vec<BuildFile>> {
    plan_build_files_with_options(metadata, workspace_root, target_names, &PlanOptions::default())
}

/// Computes the set of `BUILD` files to generate from parsed `cargo metadata` using `options`.
pub fn plan_build_files_with_options(
    metadata: &Metadata,
    workspace_root: &Path,
    target_names: &[String],
    options: &PlanOptions,
) -> Result<Vec<BuildFile>> {
    validate_plan_options(options)?;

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
    let workspace_members: HashSet<&PackageId> = metadata.workspace_members.iter().collect();
    let workspace_member_names: HashSet<&PackageName> = metadata
        .packages
        .iter()
        .filter(|pkg| pkg.source.is_none() && workspace_members.contains(&pkg.id))
        .map(|pkg| &pkg.name)
        .collect();
    info!(
        "Extracted package info for {} names identifying {} unique packages.",
        names.len(),
        packages.len()
    );

    for pkg_name in options.compile_data.keys() {
        let name = PackageName::new(pkg_name.clone());
        if !workspace_member_names.contains(&name) {
            warn!("`compile_data` configured for unknown or non-workspace package `{pkg_name}`.");
        }
    }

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
        // Match `crate_universe`'s workspace-member partition: only packages in
        // `metadata.workspace_members` without an external `source` are local workspace crates.
        // Everything else is delegated to `all_crate_deps()` (when `crates_bzl` is set) or
        // referenced under `//third_party/`.
        if package.source.is_none() && workspace_members.contains(id) {
            if let Some(relative_dir) =
                workspace_relative_dir(package.manifest_path.as_std_path(), workspace_root)?
            {
                local_target_count += 1;
                local_dir_by_id.insert(id, relative_dir.clone());
                local_packages_by_dir.entry(relative_dir).or_default().push(id);
            } else if options.crates_bzl.is_some() {
                bail!(
                    "Workspace member `{}` at `{}` lies outside workspace root `{}` and cannot be emitted in `--crates_bzl` mode.",
                    package.name,
                    package.manifest_path,
                    workspace_root.display()
                );
            }
        }
    }

    info!(
        "Computed {} total targets, of which {} are in the Cargo workspace.",
        all_targets.len(),
        local_target_count
    );

    let use_crate_universe = options.crates_bzl.is_some();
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
            let Some(selected) = select_package_targets(package, &relative_dir)? else {
                continue;
            };
            let node = nodes[pkg_id];
            let resolved_deps = collect_package_deps(
                package,
                node,
                &relative_dir,
                &packages,
                &local_dir_by_id,
                use_crate_universe,
            )?;
            let crate_features: BTreeSet<String> =
                node.features.iter().map(ToString::to_string).collect();
            let compile_data =
                options.compile_data.get(package.name.as_str()).cloned().unwrap_or_default();

            targets.extend(build_targets_for_package(
                package,
                &selected,
                &resolved_deps,
                &crate_features,
                &compile_data,
                options,
            ));
        }

        if !targets.is_empty() {
            let uses_crates_bzl =
                targets.iter().any(|t| t.external_deps.has_deps() || t.external_deps.has_aliases());
            build_files.push(BuildFile {
                relative_dir,
                crates_bzl: uses_crates_bzl.then(|| options.crates_bzl.clone()).flatten(),
                default_visibility: options.default_visibility.clone(),
                targets,
            });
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
    external_deps: ExternalDeps,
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
    package: &Package,
    node: &Node,
    current_dir: &str,
    packages: &HashMap<&PackageId, &Package>,
    local_dir_by_id: &HashMap<&PackageId, String>,
    use_crate_universe: bool,
) -> Result<ResolvedDeps> {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut proc_macro_deps: BTreeSet<String> = BTreeSet::new();
    let mut deps: BTreeSet<String> = BTreeSet::new();
    let mut external_deps = ExternalDeps::default();

    for dep in &node.deps {
        if !is_normal_dep(dep) {
            continue;
        }
        let dep_pkg = packages
            .get(&dep.pkg)
            .ok_or_else(|| anyhow!("Dependency `{}` missing from cargo metadata", dep.pkg))?;

        let is_proc_macro = dep_pkg.targets.iter().any(Target::is_proc_macro);
        let default_crate_name = library_target(dep_pkg)
            .map(|target| target.name.as_str())
            .unwrap_or(dep_pkg.name.as_str())
            .replace('-', "_");
        let is_renamed = !dep.name.is_empty() && dep.name != default_crate_name;

        if let Some(dep_dir) = local_dir_by_id.get(&dep.pkg) {
            let label = format_local_label(current_dir, dep_dir, dep_pkg.name.as_str());
            if is_proc_macro {
                proc_macro_deps.insert(label.clone());
            } else {
                deps.insert(label.clone());
            }
            if is_renamed {
                aliases.insert(label, dep.name.clone());
            }
        } else if use_crate_universe {
            if is_proc_macro {
                external_deps.proc_macro = true;
                if is_renamed {
                    warn!(
                        "Package `{}` renames external proc-macro dependency `{}` to `{}`; \
                         omitting `aliases(proc_macro = True)` because rules_rust 0.75.0 maps \
                         `_PROC_MACRO_ALIASES` from `proc-macro-dev` (provide a manual overlay \
                         BUILD file).",
                        package.name, dep_pkg.name, dep.name
                    );
                }
            } else {
                external_deps.normal = true;
                if is_renamed {
                    external_deps.normal_aliases = true;
                }
            }
        } else {
            let label = format_external_label(dep_pkg);
            if is_proc_macro {
                proc_macro_deps.insert(label.clone());
            } else {
                deps.insert(label.clone());
            }
            if is_renamed {
                aliases.insert(label, dep.name.clone());
            }
        }
    }

    Ok(ResolvedDeps { aliases, proc_macro_deps, deps, external_deps })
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

fn buildifier_load_sort_key(label: &str) -> (u8, &str) {
    let group = if label.starts_with('@') {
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

struct SelectedPackageTargets<'a> {
    lib_target: Option<(&'a Target, BazelRuleKind, String)>,
    bin_targets: Vec<(&'a Target, String)>,
    all_target_srcs: Vec<String>,
}

fn select_package_targets<'a>(
    package: &'a Package,
    relative_dir: &str,
) -> Result<Option<SelectedPackageTargets<'a>>> {
    let lib_target = library_target(package);
    let mut bin_targets: Vec<&Target> =
        package.targets.iter().filter(|target| target.is_bin()).collect();
    if lib_target.is_none() && bin_targets.is_empty() {
        warn!(
            "Package `{}` at `{}` defines no supported library or binary targets; skipping.",
            package.name, relative_dir
        );
        return Ok(None);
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

    let selected_lib = if let Some(lib_target) = lib_target {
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
            return Ok(None);
        };
        Some((lib_target, rule_kind, rel_src.clone()))
    } else {
        None
    };

    let mut selected_bins: Vec<(&Target, String)> = Vec::with_capacity(bin_targets.len());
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
            return Ok(None);
        };
        selected_bins.push((bin_target, rel_src.clone()));
    }

    Ok(Some(SelectedPackageTargets {
        lib_target: selected_lib,
        bin_targets: selected_bins,
        all_target_srcs: target_srcs_by_path.into_values().collect(),
    }))
}

fn build_targets_for_package(
    package: &Package,
    selected: &SelectedPackageTargets<'_>,
    resolved_deps: &ResolvedDeps,
    crate_features: &BTreeSet<String>,
    compile_data: &BTreeSet<String>,
    options: &PlanOptions,
) -> Vec<BazelTarget> {
    let mut targets: Vec<BazelTarget> = Vec::new();
    let mut lib_target_name: Option<String> = None;

    if let Some((lib_target, rule_kind, rel_src)) = &selected.lib_target {
        let name = package.name.to_string();
        lib_target_name = Some(name.clone());
        targets.push(BazelTarget {
            rule_kind: *rule_kind,
            name,
            srcs: target_srcs_glob(rel_src, selected.all_target_srcs.iter().map(String::as_str)),
            aliases: resolved_deps.aliases.clone(),
            compile_data: compile_data.clone(),
            crate_features: crate_features.clone(),
            crate_root: non_standard_crate_root(*rule_kind, rel_src),
            edition: lib_target.edition.as_str().to_owned(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            rustc_env: options.rustc_env.clone(),
            rustc_flags: options.rustc_flags.clone(),
            deps: resolved_deps.deps.clone(),
            external_deps: resolved_deps.external_deps,
        });
    }

    for (bin_target, rel_src) in &selected.bin_targets {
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
            srcs: target_srcs_glob(rel_src, selected.all_target_srcs.iter().map(String::as_str)),
            aliases: resolved_deps.aliases.clone(),
            compile_data: compile_data.clone(),
            crate_features: crate_features.clone(),
            crate_root: non_standard_crate_root(rule_kind, rel_src),
            edition: bin_target.edition.as_str().to_owned(),
            proc_macro_deps: resolved_deps.proc_macro_deps.clone(),
            rustc_env: options.rustc_env.clone(),
            rustc_flags: options.rustc_flags.clone(),
            deps: bin_deps,
            external_deps: resolved_deps.external_deps,
        });
    }

    targets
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
            compile_data: BTreeSet::new(),
            crate_features: BTreeSet::new(),
            crate_root: None,
            edition: String::from("2024"),
            proc_macro_deps: BTreeSet::new(),
            rustc_env: BTreeMap::new(),
            rustc_flags: Vec::new(),
            deps: BTreeSet::new(),
            external_deps: ExternalDeps::default(),
        };

        let build_file = BuildFile {
            relative_dir: String::from("crates/demo"),
            crates_bzl: None,
            default_visibility: None,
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

    #[test]
    fn crate_universe_mode_emits_all_crate_deps_aliases_features_and_overrides() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "leaf",
                        "version": "0.0.0",
                        "id": "path+file:///ws/compiler/leaf#0.0.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "leaf",
                                "src_path": "/ws/compiler/leaf/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/compiler/leaf/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "local_macros",
                        "version": "0.0.0",
                        "id": "path+file:///ws/compiler/local_macros#0.0.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["proc-macro"],
                                "crate_types": ["proc-macro"],
                                "name": "local_macros",
                                "src_path": "/ws/compiler/local_macros/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {"nightly": []},
                        "manifest_path": "/ws/compiler/local_macros/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "mixed",
                        "version": "0.0.0",
                        "id": "path+file:///ws/compiler/mixed#0.0.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "mixed",
                                "src_path": "/ws/compiler/mixed/src/lib.rs",
                                "edition": "2024"
                            }
                        ],
                        "features": {"default": ["nightly"], "nightly": []},
                        "manifest_path": "/ws/compiler/mixed/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "ext_only",
                        "version": "0.0.0",
                        "id": "path+file:///ws/compiler/ext_only#0.0.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "ext_only",
                                "src_path": "/ws/compiler/ext_only/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/ws/compiler/ext_only/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "md-5",
                        "version": "0.10.6",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "md_5",
                                "src_path": "/vendor/md-5/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/md-5/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "derive_setters",
                        "version": "0.1.6",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["proc-macro"],
                                "crate_types": ["proc-macro"],
                                "name": "derive_setters",
                                "src_path": "/vendor/derive_setters/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/derive_setters/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "portable-atomic",
                        "version": "1.13.1",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#portable-atomic@1.13.1",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "portable_atomic",
                                "src_path": "/vendor/portable-atomic/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/portable-atomic/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "dev_only",
                        "version": "0.1.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#dev_only@0.1.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"],
                                "crate_types": ["lib"],
                                "name": "dev_only",
                                "src_path": "/vendor/dev_only/src/lib.rs",
                                "edition": "2021"
                            }
                        ],
                        "features": {},
                        "manifest_path": "/vendor/dev_only/Cargo.toml",
                        "edition": "2021"
                    }
                ],
                "workspace_members": [
                    "path+file:///ws/compiler/leaf#0.0.0",
                    "path+file:///ws/compiler/local_macros#0.0.0",
                    "path+file:///ws/compiler/mixed#0.0.0",
                    "path+file:///ws/compiler/ext_only#0.0.0"
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/compiler/leaf#0.0.0",
                            "dependencies": [
                                "registry+https://github.com/rust-lang/crates.io-index#dev_only@0.1.0"
                            ],
                            "deps": [
                                {
                                    "name": "dev_only",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#dev_only@0.1.0",
                                    "dep_kinds": [{"kind": "dev", "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/compiler/local_macros#0.0.0",
                            "dependencies": [],
                            "deps": [],
                            "features": ["nightly"]
                        },
                        {
                            "id": "path+file:///ws/compiler/mixed#0.0.0",
                            "dependencies": [
                                "path+file:///ws/compiler/leaf#0.0.0",
                                "path+file:///ws/compiler/local_macros#0.0.0",
                                "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                                "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6"
                            ],
                            "deps": [
                                {
                                    "name": "leaf_alias",
                                    "pkg": "path+file:///ws/compiler/leaf#0.0.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "local_macros",
                                    "pkg": "path+file:///ws/compiler/local_macros#0.0.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "md5",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "derive_setters",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                }
                            ],
                            "features": ["nightly", "default"]
                        },
                        {
                            "id": "path+file:///ws/compiler/ext_only#0.0.0",
                            "dependencies": [
                                "registry+https://github.com/rust-lang/crates.io-index#portable-atomic@1.13.1",
                                "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6"
                            ],
                            "deps": [
                                {
                                    "name": "portable_atomic",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#portable-atomic@1.13.1",
                                    "dep_kinds": [{"kind": null, "target": "cfg(not(target_has_atomic = \"64\"))"}]
                                },
                                {
                                    "name": "derive_setters",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#md-5@0.10.6",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#derive_setters@0.1.6",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#portable-atomic@1.13.1",
                            "dependencies": [],
                            "deps": [],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#dev_only@0.1.0",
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

        let options = PlanOptions {
            crates_bzl: Some(String::from("@rust_toolchain_crates//:crates.bzl")),
            default_visibility: Some(String::from("//visibility:public")),
            rustc_flags: vec![String::from("--cap-lints=allow"), String::from("--cfg=bootstrap")],
            rustc_env: BTreeMap::from([
                (String::from("CFG_RELEASE"), String::from("1.102.0-nightly")),
                (String::from("CFG_RELEASE_CHANNEL"), String::from("nightly")),
            ]),
            compile_data: BTreeMap::from([
                (
                    String::from("mixed"),
                    BTreeSet::from([String::from("//compiler/leaf/data:srcs")]),
                ),
                (String::from("nonexistent"), BTreeSet::from([String::from("//unused:srcs")])),
            ]),
        };

        let build_files = plan_build_files_with_options(
            &metadata,
            Path::new("/ws"),
            &[String::from("mixed"), String::from("ext_only")],
            &options,
        )
        .expect("planning BUILD files should succeed");

        assert_eq!(build_files.len(), 4);

        assert_eq!(build_files[0].relative_dir, "compiler/ext_only");
        assert_eq!(
            build_files[0].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rust_toolchain_crates//:crates.bzl", "all_crate_deps")

package(default_visibility = ["//visibility:public"])

rust_library(
    name = "ext_only",
    srcs = glob(["src/**/*.rs"]),
    edition = "2021",
    proc_macro_deps = all_crate_deps(proc_macro = True),
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "CFG_RELEASE_CHANNEL": "nightly",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
    deps = all_crate_deps(normal = True),
)
"#
            )
        );

        // `leaf` has only a dev-only external dep, so it must not load `crates.bzl`.
        assert_eq!(build_files[1].relative_dir, "compiler/leaf");
        assert_eq!(build_files[1].crates_bzl, None);
        assert_eq!(
            build_files[1].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")

package(default_visibility = ["//visibility:public"])

rust_library(
    name = "leaf",
    srcs = glob(["src/**/*.rs"]),
    edition = "2024",
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "CFG_RELEASE_CHANNEL": "nightly",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
)
"#
            )
        );

        assert_eq!(build_files[2].relative_dir, "compiler/local_macros");
        assert_eq!(
            build_files[2].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_proc_macro")

package(default_visibility = ["//visibility:public"])

rust_proc_macro(
    name = "local_macros",
    srcs = glob(["src/**/*.rs"]),
    crate_features = [
        "nightly",
    ],
    edition = "2024",
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "CFG_RELEASE_CHANNEL": "nightly",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
)
"#
            )
        );

        assert_eq!(build_files[3].relative_dir, "compiler/mixed");
        assert_eq!(
            build_files[3].render(),
            format!(
                "{BUILD_FILE_HEADER}\n{}",
                r#"load("@rules_rust//rust:defs.bzl", "rust_library")
load("@rust_toolchain_crates//:crates.bzl", "aliases", "all_crate_deps")

package(default_visibility = ["//visibility:public"])

rust_library(
    name = "mixed",
    srcs = glob(["src/**/*.rs"]),
    aliases = {
        "//compiler/leaf:leaf": "leaf_alias",
    } | aliases(normal = True),
    compile_data = [
        "//compiler/leaf/data:srcs",
    ],
    crate_features = [
        "default",
        "nightly",
    ],
    edition = "2024",
    proc_macro_deps = [
        "//compiler/local_macros:local_macros",
    ] + all_crate_deps(proc_macro = True),
    rustc_env = {
        "CFG_RELEASE": "1.102.0-nightly",
        "CFG_RELEASE_CHANNEL": "nightly",
    },
    rustc_flags = [
        "--cap-lints=allow",
        "--cfg=bootstrap",
    ],
    deps = [
        "//compiler/leaf:leaf",
    ] + all_crate_deps(normal = True),
)
"#
            )
        );

        // Verify load() sorting follows Buildifier order (@ before // before :, alphabetical).
        let before_opts = PlanOptions {
            crates_bzl: Some(String::from("@crates//:crates.bzl")),
            ..PlanOptions::default()
        };
        let before_rendered = plan_build_files_with_options(
            &metadata,
            Path::new("/ws"),
            &[String::from("ext_only")],
            &before_opts,
        )
        .unwrap()[0]
            .render();
        assert!(
            before_rendered.contains(
                "load(\"@crates//:crates.bzl\", \"all_crate_deps\")\nload(\"@rules_rust//rust:defs.bzl\", \"rust_library\")\n"
            ),
            "unexpected load order:\n{before_rendered}"
        );

        let local_opts = PlanOptions {
            crates_bzl: Some(String::from("//crates:crates.bzl")),
            ..PlanOptions::default()
        };
        let local_rendered = plan_build_files_with_options(
            &metadata,
            Path::new("/ws"),
            &[String::from("ext_only")],
            &local_opts,
        )
        .unwrap()[0]
            .render();
        assert!(
            local_rendered.contains(
                "load(\"@rules_rust//rust:defs.bzl\", \"rust_library\")\nload(\"//crates:crates.bzl\", \"all_crate_deps\")\n"
            ),
            "unexpected load order:\n{local_rendered}"
        );
    }

    #[test]
    fn crate_universe_external_alias_variants() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "pm_only",
                        "version": "0.1.0",
                        "id": "path+file:///ws/pm_only#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "pm_only", "src_path": "/ws/pm_only/src/lib.rs", "edition": "2024"
                        }],
                        "features": {},
                        "manifest_path": "/ws/pm_only/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "both",
                        "version": "0.1.0",
                        "id": "path+file:///ws/both#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "both", "src_path": "/ws/both/src/lib.rs", "edition": "2024"
                        }],
                        "features": {},
                        "manifest_path": "/ws/both/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "ext_pm",
                        "version": "1.0.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [{
                            "kind": ["proc-macro"], "crate_types": ["proc-macro"],
                            "name": "ext_pm", "src_path": "/v/ext_pm/src/lib.rs", "edition": "2021"
                        }],
                        "features": {},
                        "manifest_path": "/v/ext_pm/Cargo.toml",
                        "edition": "2021"
                    },
                    {
                        "name": "ext_lib",
                        "version": "1.0.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#ext_lib@1.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "ext_lib", "src_path": "/v/ext_lib/src/lib.rs", "edition": "2021"
                        }],
                        "features": {},
                        "manifest_path": "/v/ext_lib/Cargo.toml",
                        "edition": "2021"
                    }
                ],
                "workspace_members": [
                    "path+file:///ws/pm_only#0.1.0",
                    "path+file:///ws/both#0.1.0"
                ],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/pm_only#0.1.0",
                            "dependencies": ["registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0"],
                            "deps": [{
                                "name": "renamed_pm",
                                "pkg": "registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0",
                                "dep_kinds": [{"kind": null, "target": null}]
                            }],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/both#0.1.0",
                            "dependencies": [
                                "registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0",
                                "registry+https://github.com/rust-lang/crates.io-index#ext_lib@1.0.0"
                            ],
                            "deps": [
                                {
                                    "name": "renamed_pm",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                },
                                {
                                    "name": "renamed_lib",
                                    "pkg": "registry+https://github.com/rust-lang/crates.io-index#ext_lib@1.0.0",
                                    "dep_kinds": [{"kind": null, "target": null}]
                                }
                            ],
                            "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#ext_pm@1.0.0",
                            "dependencies": [], "deps": [], "features": []
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#ext_lib@1.0.0",
                            "dependencies": [], "deps": [], "features": []
                        }
                    ],
                    "root": null
                },
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );

        let options = PlanOptions {
            crates_bzl: Some(String::from("@rust_toolchain_crates//:crates.bzl")),
            ..PlanOptions::default()
        };
        let files = plan_build_files_with_options(
            &metadata,
            Path::new("/ws"),
            &[String::from("pm_only"), String::from("both")],
            &options,
        )
        .unwrap();

        // External proc-macro aliases are omitted because rules_rust 0.75.0 maps
        // `_PROC_MACRO_ALIASES` from `proc-macro-dev` rather than `proc-macro`.
        let both_rendered = files[0].render();
        assert!(both_rendered.contains("    aliases = aliases(normal = True),\n"));
        assert!(!both_rendered.contains("aliases(normal = True, proc_macro = True)"));

        let pm_only_rendered = files[1].render();
        assert!(!pm_only_rendered.contains("aliases"));
        assert!(
            pm_only_rendered.contains("    proc_macro_deps = all_crate_deps(proc_macro = True),\n")
        );
    }

    #[test]
    fn crate_universe_workspace_member_partition() {
        let excluded_metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "member",
                        "version": "0.1.0",
                        "id": "path+file:///ws/member#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "member", "src_path": "/ws/member/src/lib.rs", "edition": "2024"
                        }],
                        "features": {},
                        "manifest_path": "/ws/member/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "excluded_dep",
                        "version": "0.1.0",
                        "id": "path+file:///ws/excluded/dep#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "excluded_dep", "src_path": "/ws/excluded/dep/src/lib.rs", "edition": "2024"
                        }],
                        "features": {},
                        "manifest_path": "/ws/excluded/dep/Cargo.toml",
                        "edition": "2024"
                    }
                ],
                "workspace_members": ["path+file:///ws/member#0.1.0"],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/member#0.1.0",
                            "dependencies": ["path+file:///ws/excluded/dep#0.1.0"],
                            "deps": [{
                                "name": "excluded_dep",
                                "pkg": "path+file:///ws/excluded/dep#0.1.0",
                                "dep_kinds": [{"kind": null, "target": null}]
                            }],
                            "features": []
                        },
                        {
                            "id": "path+file:///ws/excluded/dep#0.1.0",
                            "dependencies": [], "deps": [], "features": []
                        }
                    ],
                    "root": null
                },
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );
        let options = PlanOptions {
            crates_bzl: Some(String::from("@rust_toolchain_crates//:crates.bzl")),
            ..PlanOptions::default()
        };
        let files = plan_build_files_with_options(
            &excluded_metadata,
            Path::new("/ws"),
            &[String::from("member")],
            &options,
        )
        .unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_dir, "member");
        assert!(files[0].targets[0].deps.is_empty());
        assert!(files[0].targets[0].external_deps.normal);

        let outside_member = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "outside",
                        "version": "0.1.0",
                        "id": "path+file:///other/outside#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "outside", "src_path": "/other/outside/src/lib.rs", "edition": "2024"
                        }],
                        "features": {},
                        "manifest_path": "/other/outside/Cargo.toml",
                        "edition": "2024"
                    }
                ],
                "workspace_members": ["path+file:///other/outside#0.1.0"],
                "resolve": {
                    "nodes": [{
                        "id": "path+file:///other/outside#0.1.0",
                        "dependencies": [], "deps": [], "features": []
                    }],
                    "root": null
                },
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );
        let err = plan_build_files_with_options(
            &outside_member,
            Path::new("/ws"),
            &[String::from("outside")],
            &options,
        )
        .expect_err("workspace member outside root must fail in --crates_bzl mode");
        assert!(err.to_string().contains("outside workspace root"), "unexpected error: {err}");
    }

    #[test]
    fn starlark_escaping_and_plan_option_validation() {
        let mut escaped = String::new();
        write_starlark_string(&mut escaped, "a\"b\\c\nd\re\tf\x07\x7f\u{0085}");
        assert_eq!(escaped, "\"a\\\"b\\\\c\\nd\\re\\tf\\007\\177\\302\\205\"");

        let invalid_cases = [
            PlanOptions { crates_bzl: Some(String::new()), ..PlanOptions::default() },
            PlanOptions {
                crates_bzl: Some(String::from("@a//:b c.bzl")),
                ..PlanOptions::default()
            },
            PlanOptions { crates_bzl: Some(String::from("crates.bzl")), ..PlanOptions::default() },
            PlanOptions { default_visibility: Some(String::new()), ..PlanOptions::default() },
            PlanOptions {
                default_visibility: Some(String::from("public")),
                ..PlanOptions::default()
            },
            PlanOptions { rustc_flags: vec![String::new()], ..PlanOptions::default() },
            PlanOptions { rustc_flags: vec![String::from("--cfg=a\0b")], ..PlanOptions::default() },
            PlanOptions {
                rustc_env: BTreeMap::from([(String::new(), String::from("1"))]),
                ..PlanOptions::default()
            },
            PlanOptions {
                rustc_env: BTreeMap::from([(String::from("A=B"), String::from("1"))]),
                ..PlanOptions::default()
            },
            PlanOptions {
                rustc_env: BTreeMap::from([(String::from("A B"), String::from("1"))]),
                ..PlanOptions::default()
            },
            PlanOptions {
                rustc_env: BTreeMap::from([(String::from("A\nB"), String::from("1"))]),
                ..PlanOptions::default()
            },
            PlanOptions {
                rustc_env: BTreeMap::from([(String::from("A"), String::from("1\0"))]),
                ..PlanOptions::default()
            },
            PlanOptions {
                compile_data: BTreeMap::from([(
                    String::new(),
                    BTreeSet::from([String::from("//data:srcs")]),
                )]),
                ..PlanOptions::default()
            },
            PlanOptions {
                compile_data: BTreeMap::from([(
                    String::from("bad pkg"),
                    BTreeSet::from([String::from("//data:srcs")]),
                )]),
                ..PlanOptions::default()
            },
            PlanOptions {
                compile_data: BTreeMap::from([(
                    String::from("pkg"),
                    BTreeSet::from([String::new()]),
                )]),
                ..PlanOptions::default()
            },
        ];
        for opts in &invalid_cases {
            assert!(validate_plan_options(opts).is_err(), "expected error for {opts:?}");
        }
    }

    #[test]
    fn crate_universe_lib_and_bin_and_merged_load() {
        let metadata = parse_metadata(
            r#"{
                "packages": [
                    {
                        "name": "tool",
                        "version": "0.1.0",
                        "id": "path+file:///ws/tool#0.1.0",
                        "source": null,
                        "dependencies": [],
                        "targets": [
                            {
                                "kind": ["lib"], "crate_types": ["lib"],
                                "name": "tool", "src_path": "/ws/tool/src/lib.rs", "edition": "2024"
                            },
                            {
                                "kind": ["bin"], "crate_types": ["bin"],
                                "name": "tool", "src_path": "/ws/tool/src/main.rs", "edition": "2024"
                            }
                        ],
                        "features": {"default": []},
                        "manifest_path": "/ws/tool/Cargo.toml",
                        "edition": "2024"
                    },
                    {
                        "name": "ext",
                        "version": "1.0.0",
                        "id": "registry+https://github.com/rust-lang/crates.io-index#ext@1.0.0",
                        "source": "registry+https://github.com/rust-lang/crates.io-index",
                        "dependencies": [],
                        "targets": [{
                            "kind": ["lib"], "crate_types": ["lib"],
                            "name": "ext", "src_path": "/cargo/ext/src/lib.rs", "edition": "2021"
                        }],
                        "features": {},
                        "manifest_path": "/cargo/ext/Cargo.toml",
                        "edition": "2021"
                    }
                ],
                "workspace_members": ["path+file:///ws/tool#0.1.0"],
                "resolve": {
                    "nodes": [
                        {
                            "id": "path+file:///ws/tool#0.1.0",
                            "dependencies": ["registry+https://github.com/rust-lang/crates.io-index#ext@1.0.0"],
                            "deps": [{
                                "name": "ext",
                                "pkg": "registry+https://github.com/rust-lang/crates.io-index#ext@1.0.0",
                                "dep_kinds": [{"kind": null, "target": null}]
                            }],
                            "features": ["default"]
                        },
                        {
                            "id": "registry+https://github.com/rust-lang/crates.io-index#ext@1.0.0",
                            "dependencies": [], "deps": [], "features": []
                        }
                    ],
                    "root": null
                },
                "target_directory": "/ws/target",
                "version": 1,
                "workspace_root": "/ws"
            }"#,
        );
        let options = PlanOptions {
            crates_bzl: Some(String::from("@rules_rust//rust:defs.bzl")),
            compile_data: BTreeMap::from([
                (String::from("tool"), BTreeSet::from([String::from("//data:srcs")])),
                (String::from("ext"), BTreeSet::from([String::from("//ignored:srcs")])),
            ]),
            ..PlanOptions::default()
        };
        let files = plan_build_files_with_options(
            &metadata,
            Path::new("/ws"),
            &[String::from("tool")],
            &options,
        )
        .unwrap();
        assert_eq!(files.len(), 1);
        let rendered = files[0].render();
        assert!(rendered.contains(
            "load(\"@rules_rust//rust:defs.bzl\", \"all_crate_deps\", \"rust_binary\", \"rust_library\")\n"
        ));
        assert_eq!(rendered.matches("load(").count(), 1);
        assert!(rendered.contains("    deps = all_crate_deps(normal = True),\n"));
        assert!(rendered.contains(
            "    deps = [\n        \":tool\",\n    ] + all_crate_deps(normal = True),\n"
        ));
        assert_eq!(rendered.matches("//data:srcs").count(), 2);
        assert!(!rendered.contains("//ignored:srcs"));
    }
}
