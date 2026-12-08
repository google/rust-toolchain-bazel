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

use std::path::PathBuf;

use anyhow::Result;
use cargo_to_bazel::Options;
use clap::builder::PathBufValueParser;
use clap::{ArgAction, Command, arg};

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

    let options = Options { crate_path, target_names, output_path };
    cargo_to_bazel::generate_build_files(&options)
}
