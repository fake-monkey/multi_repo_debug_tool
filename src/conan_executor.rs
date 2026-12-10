use crate::HashType;
use crate::conanfile;
use crate::task::{IncrementalTask, TaskMeta};
use diag_trace::command_execution::print_command_force;
use diag_trace::{self as diag, LocContextExt, anyhow_loc, err_loc};
use log::info;
use serde_json::Value;
use std::{
    collections::hash_map::DefaultHasher,
    fs,
    hash::{Hash, Hasher},
    path::PathBuf,
    process::Command,
};

pub struct ConanInstallInput {
    pub repo_dir: PathBuf,
    pub extra_options: Vec<String>,
    pub need_install: bool,
    pub need_update: bool,
}

pub struct ConanInstallOutput {
    pub conan_toolchain_path: Option<PathBuf>,
    pub new_conan_toolchain_hash: Option<HashType>,
}

pub struct ConanInstallTask {}

fn extract_generators_folder(stdout: &[u8]) -> Option<PathBuf> {
    let text = String::from_utf8_lossy(stdout);
    let json = serde_json::from_str::<Value>(&text).ok()?;
    json.get("graph")?
        .get("nodes")?
        .get("0")?
        .get("generators_folder")?
        .as_str()
        .map(|s| PathBuf::from(s))
}

/// Keep native options opaque; the JSON output remains the source of generated paths.
fn conan_install_command(input: &ConanInstallInput) -> Command {
    let mut command = Command::new("conan");
    command
        .args(["install", ".", "--format=json"])
        .args(&input.extra_options)
        .current_dir(&input.repo_dir);
    if input.need_update {
        command.arg("--update");
    }
    command
}

pub fn conan_install(
    install_input: &ConanInstallInput,
    last_fingerprint: &anyhow::Result<HashType>,
) -> anyhow::Result<(ConanInstallOutput, HashType)> {
    let repo_dir = &install_input.repo_dir;

    // 通过 conanfile.get_conanfile_content 获得 conanfile 路径，并计算hash
    let conanfile_content = conanfile::get_conanfile_content(repo_dir)?;
    let mut hasher = DefaultHasher::new();
    conanfile_content.hash(&mut hasher);
    install_input.extra_options.hash(&mut hasher);
    let new_conanfile_hash = hasher.finish();

    // Local input changes require another install. Checking for remote updates is opt-in.
    let fingerprint_changed = match last_fingerprint {
        Ok(fingerprint) => new_conanfile_hash != *fingerprint,
        Err(_) => true,
    };

    let need_install = install_input.need_install || install_input.need_update || fingerprint_changed;

    let (new_conan_toolchain_hash, conan_toolchain_path) = if need_install {
        let mut command = conan_install_command(install_input);
        print_command_force(&command);
        let cmd_output = diag::command_execution::execute_and_print_output_force(&mut command)
            .with_loc_context(|| "conan install 命令执行失败")?;
        let generators_folder = extract_generators_folder(&cmd_output.stdout)
            .ok_or_else(|| anyhow_loc!("Failed to extract generators folder from conan output"))?;

        let conan_toolchain_path = generators_folder.join("conan_toolchain.cmake");
        info!("Conan toolchain path: {}", &conan_toolchain_path.display());

        if conan_toolchain_path.exists() {
            let content = fs::read_to_string(&conan_toolchain_path).with_loc_context(|| {
                format!(
                    "Failed to read conan toolchain file for hash calculation: {}",
                    conan_toolchain_path.display()
                )
            })?;
            let mut hasher = DefaultHasher::new();
            content.hash(&mut hasher);
            (Some(hasher.finish()), Some(conan_toolchain_path))
        } else {
            return err_loc!(
                "Conan toolchain file not found at expected path: {:?}",
                conan_toolchain_path
            );
        }
    } else {
        (None, None)
    };

    Ok((
        ConanInstallOutput {
            conan_toolchain_path,
            new_conan_toolchain_hash: new_conan_toolchain_hash,
        },
        new_conanfile_hash,
    ))
}

impl TaskMeta for ConanInstallTask {
    fn id(&self) -> &'static str {
        "conan_install"
    }
}

impl IncrementalTask for ConanInstallTask {
    type Input<'a> = ConanInstallInput;
    type Output = ConanInstallOutput;
    type Fingerprint = HashType;

    fn execute<'a>(
        &self,
        input: Self::Input<'a>,
        last_fingerprint: &anyhow::Result<Self::Fingerprint>,
    ) -> anyhow::Result<(Self::Output, Self::Fingerprint)> {
        conan_install(&input, last_fingerprint)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_command_uses_native_output_defaults_and_preserves_arguments() {
        let mut input = ConanInstallInput {
            repo_dir: PathBuf::from("repo"),
            extra_options: vec![],
            need_install: true,
            need_update: false,
        };
        let args = |input: &ConanInstallInput| {
            conan_install_command(input)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(args(&input), ["install", ".", "--format=json"]);
        input.need_update = true;
        assert_eq!(args(&input), ["install", ".", "--format=json", "--update"]);
        input.need_update = false;
        input.extra_options =
            vec!["--output-folder".into(), "path with spaces".into()];
        assert_eq!(
            args(&input),
            [
                "install",
                ".",
                "--format=json",
                "--output-folder",
                "path with spaces"
            ]
        );
        assert_eq!(
            extract_generators_folder(
                br#"{"graph":{"nodes":{"0":{"generators_folder":"actual/generators"}}}}"#
            ),
            Some(PathBuf::from("actual/generators"))
        );
    }
}
