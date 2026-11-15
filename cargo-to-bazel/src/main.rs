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

use anyhow::anyhow;
use anyhow::Result;
use cargo_metadata::MetadataCommand;
use cargo_metadata::Package;
use cargo_metadata::PackageId;
use cargo_metadata::PackageName;
use cargo_metadata::TargetKind;
use clap::ArgAction;
use clap::Command;
use clap::builder::PathBufValueParser;
use clap::arg;
use tracing::info;
use tracing::error;
use tracing::warn;
use tracing_subscriber;

use std::io::BufWriter;
use std::io::Write;
use std::path::PathBuf;
use std::collections::HashMap;
use std::collections::HashSet;
use std::str::FromStr;

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let matches = Command::new("cargo-to-bazel")
        .arg_required_else_help(true)
        .arg(arg!(-c --crate_path <FILE> "Path to input crate to process")
            .required(true)
            .value_parser(PathBufValueParser::new())
        )
        .arg(arg!(-t --target_name <STRING> "Target to generate BUILD files for")
            .required(true)
            .action(ArgAction::Append)
        )
        .arg(arg!(-o --output_path <PATH> "Root path for generated output BUILD files")
            .value_parser(PathBufValueParser::new())
        )
        .get_matches();

    let crate_path = matches.get_one::<PathBuf>("crate_path").unwrap();
    let manifest_root = crate_path.canonicalize()?;
    let manifest_root = manifest_root.parent().unwrap();
    let output_path = if let Some(path) = matches.get_one::<PathBuf>("output_path") {
        path.canonicalize()?
    } else {
        info!("Output path not specified, using manifest root at {}", manifest_root.display());
        manifest_root.to_path_buf()
    };

    info!("Loading metadata from `{}`.", crate_path.display());
    let metadata = MetadataCommand::new()
        .manifest_path(crate_path)
        .exec()?;

    // The metadata contains unordered lists of all packages in the transitive
    // closure of the workspace. The unique identifier of each package is the
    // `PackageId`, as multiple versions of the same package name, for example,
    // may end up included in the transitive closure. We build two maps of
    // references between names and all `PackageId`s describing those names,
    // and the full package information for each `Package` uniquely described
    // by that `PackageId`.
    let mut names: HashMap<&PackageName, Vec<&PackageId>> = HashMap::new();
    let mut packages: HashMap<&PackageId, &Package> = HashMap::new();        
    names.reserve(metadata.packages.len());
    packages.reserve(metadata.packages.len());
    for pkg in metadata.packages.iter() {
        if let Some(list) = names.get_mut(&pkg.name) {
            list.push(&pkg.id);
        } else {
            names.insert(&pkg.name, vec![&pkg.id]);
        }
        packages.insert(&pkg.id, pkg);
    }
    info!("Extracted package info for {} names identifying {} unique packages.", names.len(), packages.len());

    // Now we build a similar map for the dependency graph, which is also
    // provided as an 
    let resolve = metadata.resolve.unwrap();
    let deps: HashMap<&PackageId, HashSet<&PackageId>> = HashMap::from_iter(
        resolve.nodes.iter().map(|k| return (&k.id, HashSet::from_iter(k.dependencies.iter()))));
    
    // Compute transitive set of all specified targets and their dependencies.
    // We start by uniquely identifying the specified targets from their names.
    let target_names = matches.get_many::<String>("target_name").unwrap();
    let mut working_stack: Vec<&PackageId> = Vec::new();

    // For now input package names must uniquely identify a single `PackageId`,
    // but we could also easily add a second command-line argument to allow
    // people tp specify `PackageId`s directly, if needed.
    for tn in target_names {
        let name = PackageName::new(tn.clone());
        if let Some(list) = names.get(&name) {
            if list.len() > 1 {
                error!("The target name `{}` is ambiguous.", name);
                return Err(anyhow!("Ambiguous target name"));
            }
            working_stack.push(list[0]);
        } else {
            error!("The target name `{}` is not defined.", name);
            return Err(anyhow!("Missing target name"));
        }
    }

    info!("Computing closure of transitive deps from {} roots.", working_stack.len());

    let mut all_targets: HashSet<&PackageId> = HashSet::new();
    let mut local_build_files: HashMap<String, Vec<&PackageId>> = HashMap::new();
    let mut local_targets = 0;

    while !working_stack.is_empty() {
        let id = working_stack.pop().unwrap();
        if !all_targets.insert(id) {
            continue;
        }

        // Novel entry, append its dependencies to the working stack.
        working_stack.append(&mut Vec::from_iter(deps[id].iter().cloned()));

        let package = packages[id];
        // Local packages do not provide a `source` entry.
        if package.source.is_none() {
            local_targets += 1;
            let build_path = package.manifest_path.strip_prefix(manifest_root)?.parent().unwrap().to_string();
            if let Some(target_list) = local_build_files.get_mut(&build_path) {
                target_list.push(&package.id);
            } else {
                local_build_files.insert(build_path, vec![&package.id]);
            }
        } else {
//            info!("** external package {}v{} at {}", package.name, package.version, package.source.as_ref().unwrap());
        }
        
    }
    info!("Computed {} total targets, of which {} are local.", all_targets.len(), local_targets);

    for (path, package_ids) in local_build_files {
        let build_path = output_path.join(PathBuf::from_str(&path)?.join("BUILD"));
        if build_path.exists() {
            warn!("Skipping generation of already existing BUILD file at {}", build_path.display());
            continue;
        }
        info!("Generating {} targets in BUILD file at {}", package_ids.len(), build_path.display());
        let mut writer = BufWriter::new(std::fs::File::create(&build_path)?);
        writer.write(r#"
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

load("@rules_rust//rust:rust_binary.bzl", "rust_library", "rust_proc_macro")

"#.as_bytes())?;
        for id in package_ids {
            // FIXME: the way `srcs` is computed below will fall over if there's
            // more than one package id in this file mapping..
            let package = packages[id];
            let target = package.targets.get(0).unwrap();
            let target_kind = target.kind.get(0).unwrap();
            let target_open = 
            match target_kind {
                TargetKind::Lib => "rust_library",
                TargetKind::ProcMacro => "rust_proc_macro",
                _ => panic!("Unhandled target kind {} in {} name {}", target_kind, build_path.display(), package.name)
            };
            writer.write_fmt(format_args!("{}(\n", target_open))?;

            // name
            writer.write_fmt(format_args!("    name = \"{}\",\n", package.name))?;

            // sources
            writer.write("    srcs = [\n".as_bytes())?;
            let glob_path = String::from_str(manifest_root.to_str().unwrap())? + "/" + &path + "/src/**/*.rs" ;
            info!("globbing on: {}", glob_path);
            for g in glob::glob(&glob_path)? {
                let src = g.as_ref().unwrap().strip_prefix(manifest_root)?;
                let src = src.strip_prefix(&path)?;
                writer.write_fmt(format_args!("        \"{}\",\n", src.display()))?;
            }
            writer.write("    ],\n".as_bytes())?;

            // close target
            writer.write(")\n\n".as_bytes())?;
        }
    }

    Ok(())
}
