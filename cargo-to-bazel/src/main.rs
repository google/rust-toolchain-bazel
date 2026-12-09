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

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use cargo_to_bazel::Options;
use clap::builder::PathBufValueParser;
use clap::{ArgAction, Command, arg};

fn parse_key_value<'a>(flag: &str, raw: &'a str, expected: &str) -> Result<(&'a str, &'a str)> {
    raw.split_once('=').ok_or_else(|| anyhow!("Invalid {flag} value `{raw}`: expected {expected}"))
}

fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let matches = Command::new("cargo-to-bazel")
        .arg_required_else_help(true)
        .arg(
            arg!(-c --crate_path <FILE> "Path to input crate to process")
                .required(true)
                .value_parser(PathBufValueParser::new()),
        )
        .arg(
            arg!(-t --target_name <STRING> "Target to generate BUILD files for")
                .required(true)
                .action(ArgAction::Append),
        )
        .arg(
            arg!(-o --output_path <PATH> "Root path for generated output BUILD files")
                .value_parser(PathBufValueParser::new()),
        )
        .arg(
            arg!(--locked "Pass --locked to `cargo metadata` so Cargo.lock is never modified")
                .action(ArgAction::SetTrue),
        )
        .arg(arg!(
            --crates_bzl <LABEL>
            "crate_universe `.bzl` label providing `all_crate_deps` and `aliases` for external dependencies"
        ))
        .arg(arg!(
            --default_visibility <LABEL>
            "Default visibility label emitted in a `package(default_visibility = [...])` declaration"
        ))
        .arg(
            arg!(--rustc_flag <FLAG> "Extra `rustc_flags` entry emitted on every generated target")
                .action(ArgAction::Append)
                .allow_hyphen_values(true),
        )
        .arg(
            arg!(
                --rustc_env <KEY_VALUE>
                "Extra `rustc_env` entry (`KEY=VALUE`) emitted on every generated target"
            )
            .action(ArgAction::Append),
        )
        .arg(
            arg!(
                --compile_data <PKG_LABEL>
                "Extra `compile_data` label (`PACKAGE=LABEL`) for a specific Cargo package"
            )
            .action(ArgAction::Append),
        )
        .get_matches();

    let crate_path = matches
        .get_one::<PathBuf>("crate_path")
        .expect("required `crate_path` argument must be present")
        .clone();
    let target_names: Vec<String> = matches
        .get_many::<String>("target_name")
        .expect("required `target_name` argument must be present")
        .cloned()
        .collect();
    let output_path = matches.get_one::<PathBuf>("output_path").cloned();
    let locked = matches.get_flag("locked");
    let crates_bzl = matches.get_one::<String>("crates_bzl").cloned();
    let default_visibility = matches.get_one::<String>("default_visibility").cloned();
    let rustc_flags: Vec<String> =
        matches.get_many::<String>("rustc_flag").into_iter().flatten().cloned().collect();

    let mut rustc_env: BTreeMap<String, String> = BTreeMap::new();
    for raw in matches.get_many::<String>("rustc_env").into_iter().flatten() {
        let (key, value) = parse_key_value("--rustc_env", raw, "KEY=VALUE")?;
        if rustc_env.insert(key.to_owned(), value.to_owned()).is_some() {
            bail!("Duplicate --rustc_env key `{key}`.");
        }
    }

    let mut compile_data: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for raw in matches.get_many::<String>("compile_data").into_iter().flatten() {
        let (pkg, label) = parse_key_value("--compile_data", raw, "PACKAGE=LABEL")?;
        compile_data.entry(pkg.to_owned()).or_default().insert(label.to_owned());
    }

    let options = Options {
        crate_path,
        target_names,
        output_path,
        locked,
        crates_bzl,
        default_visibility,
        rustc_flags,
        rustc_env,
        compile_data,
    };
    cargo_to_bazel::generate_build_files(&options)
}
