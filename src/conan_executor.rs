use crate::cmake_packages::{PackageRoot, discover_exports};
use crate::task::{CoreTask, TaskMeta};
use diag_trace::command_execution::print_command_force;
use diag_trace::{self as diag, LocContextExt, anyhow_loc};
use serde_json::Value;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::{path::PathBuf, process::Command};

pub struct ConanInstallInput {
    pub repo_dir: PathBuf,
    pub extra_options: Vec<String>,
    pub need_install: bool,
    pub need_update: bool,
}

/// Files and package exports produced by one successful Conan install.
pub struct ConanInstallOutput {
    pub toolchain_path: Option<PathBuf>,
    pub toolchain_hash: crate::HashType,
    pub packages: Vec<PackageRoot>,
}

pub struct ConanInstallTask {}

fn parse_install_output(stdout: &[u8]) -> anyhow::Result<ConanInstallOutput> {
    let json: Value = serde_json::from_slice(stdout)?;
    let nodes = json["graph"]["nodes"]
        .as_object()
        .ok_or_else(|| anyhow_loc!("Missing Conan dependency graph in install output"))?;
    let toolchain_path = nodes
        .get("0")
        .and_then(|root| root["generators_folder"].as_str())
        .map(|folder| PathBuf::from(folder).join("conan_toolchain.cmake"))
        .filter(|path| path.is_file());
    // 只在本工具安装成功后采样。项目配置时可能覆盖同一路径，不能在下次配置时重读。
    let content = toolchain_path
        .as_ref()
        .map(|path| {
            std::fs::read(path)
                .with_loc_context(|| format!("Failed to read Conan toolchain '{}'", path.display()))
        })
        .transpose()?;
    let mut hasher = DefaultHasher::new();
    content.hash(&mut hasher);
    let toolchain_hash = hasher.finish();
    let mut packages = Vec::new();
    // serde_json orders object keys lexically. Conan numbers nodes in graph order.
    let mut ordered: Vec<_> = nodes.iter().collect();
    ordered.sort_by_key(|(id, _)| id.parse::<u64>().unwrap_or(u64::MAX));
    for (_, node) in ordered {
        if node["context"] != "host" || node["recipe"] == "Editable" || node["binary"] == "Editable"
        {
            continue;
        }
        let Some(folder) = node["package_folder"].as_str() else {
            continue;
        };
        let name = node["name"]
            .as_str()
            .ok_or_else(|| anyhow_loc!("Missing name for Conan package {}", node["ref"]))?;
        let root = PathBuf::from(folder);
        let exports = discover_exports(&root).with_loc_context(|| {
            format!(
                "Failed to discover CMake exports for Conan package {}",
                node["ref"]
            )
        })?;
        if !exports.is_empty() {
            packages.push(PackageRoot {
                name: name.to_owned(),
                root,
                exports,
            });
        }
    }
    Ok(ConanInstallOutput {
        toolchain_path,
        toolchain_hash,
        packages,
    })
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

fn conan_install(input: &ConanInstallInput) -> anyhow::Result<Option<ConanInstallOutput>> {
    if !input.need_install && !input.need_update {
        return Ok(None);
    }
    let mut command = conan_install_command(input);
    print_command_force(&command);
    let output = diag::command_execution::execute_and_print_output_force(&mut command)
        .with_loc_context(|| "conan install 命令执行失败")?;
    parse_install_output(&output.stdout).map(Some)
}

impl TaskMeta for ConanInstallTask {
    fn id(&self) -> &'static str {
        "conan_install"
    }
}

impl CoreTask for ConanInstallTask {
    type Input<'a> = ConanInstallInput;
    type Output = Option<ConanInstallOutput>;

    fn execute(&self, input: Self::Input<'_>) -> anyhow::Result<Self::Output> {
        conan_install(&input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_hash_tracks_generated_content() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("repo-debug-install-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let json = serde_json::to_vec(
            &serde_json::json!({"graph":{"nodes":{"0":{"generators_folder":dir}}}}),
        )?;
        let path = dir.join("conan_toolchain.cmake");
        let missing = parse_install_output(&json)?;
        std::fs::write(&path, "set(X 1)")?;
        let first = parse_install_output(&json)?;
        assert_ne!(first.toolchain_hash, missing.toolchain_hash);
        assert_eq!(
            first.toolchain_hash,
            parse_install_output(&json)?.toolchain_hash
        );
        std::fs::write(&path, "set(X 2)")?;
        assert_ne!(
            first.toolchain_hash,
            parse_install_output(&json)?.toolchain_hash
        );
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn reads_host_packages_in_numeric_graph_order() -> anyhow::Result<()> {
        let directory =
            std::env::temp_dir().join(format!("repo-debug-graph-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&directory)?;
        let path = directory.join("WidgetConfig.cmake");
        std::fs::write(&path, "")?;
        crate::cmake_packages::write_manifest(&directory)?;
        let json = serde_json::json!({ "graph": { "nodes": {
            "0": { "context": "host", "package_folder": null },
            "10": { "context": "host", "name": "widget_bundle", "package_folder": directory.join(".") },
            "2": { "context": "host", "name": "widget", "package_folder": directory },
            "1": { "context": "build", "package_folder": "unavailable-build-package" },
            "3": { "context": "host", "recipe": "Editable", "package_folder": "unavailable-editable" }
        } } });
        let parsed = parse_install_output(&serde_json::to_vec(&json)?)?;
        assert_eq!(parsed.packages.len(), 2);
        assert_eq!(parsed.packages[0].root.as_os_str(), directory.as_os_str());
        assert_eq!(
            parsed.packages[1].root.as_os_str(),
            directory.join(".").as_os_str()
        );
        assert_eq!(
            parsed.packages[0].exports[0].config,
            PathBuf::from("WidgetConfig.cmake")
        );
        std::fs::remove_file(path)?;
        std::fs::remove_file(directory.join("conanmanifest.txt"))?;
        std::fs::remove_dir(directory)?;
        Ok(())
    }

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
        input.extra_options = vec!["--output-folder".into(), "path with spaces".into()];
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
    }
}
