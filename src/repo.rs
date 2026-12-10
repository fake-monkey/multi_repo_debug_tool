use crate::{conanfile, repo_config::RepoConfig};
use diag_trace::{self as diag, LocContextExt, anyhow_loc, err_loc};
use log::{debug, info};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

/// 从Git URL中解析出仓库的默认路径（仓库名称）
/// 支持的URL格式：
/// - https://github.com/user/repo.git
/// - https://github.com/user/repo
/// - git@github.com:user/repo.git
/// - git://github.com/user/repo.git
pub fn parse_repo_path_from_url(url: &str) -> Option<String> {
    let url = url.trim();

    // 移除 .git 后缀（如果存在）
    let url_without_git = url.strip_suffix(".git").unwrap_or(url);

    // 处理不同的URL格式
    let repo_name = if url_without_git.starts_with("git@") {
        // SSH格式: git@github.com:user/repo 或 git@github.com:user/path/to/repo
        url_without_git
            .split(':')
            .last()
            .and_then(|s| s.split('/').last())
    } else if url_without_git.contains("://") {
        // HTTP/HTTPS/GIT格式: https://github.com/user/repo
        url_without_git
            .split("://")
            .last()
            .and_then(|s| s.split('/').last())
            .and_then(|s| if s.is_empty() { None } else { Some(s) })
    } else if url_without_git.contains(':') {
        // 可能是简化的SSH格式
        url_without_git
            .split(':')
            .last()
            .and_then(|s| s.split('/').last())
    } else {
        // 直接是路径格式
        url_without_git.split('/').last()
    };

    repo_name.filter(|s| !s.is_empty()).map(|s| s.to_string())
}

/// 从URL自动下载仓库到指定目录，返回下载后的仓库相对路径
pub fn download_repo_from_url(url: &str, base_path: &Path) -> anyhow::Result<PathBuf> {
    // 解析仓库名称
    let repo_name = parse_repo_path_from_url(url)
        .ok_or_else(|| anyhow_loc!("无法从URL解析仓库名称: {}", url))?;
    let target_path = base_path.join(&repo_name);
    // 检查目录是否已存在
    if target_path.exists() {
        return Ok(PathBuf::from(repo_name));
    }

    let parent_path = base_path;

    // 确保父目录存在
    if !parent_path.exists() {
        fs::create_dir_all(parent_path).with_loc_context(|| "创建父目录失败")?;
    }

    // 执行 git clone
    info!("正在从 {} 下载仓库到 {} ...", url, target_path.display());

    let mut clone_cmd = Command::new("git");
    clone_cmd
        .arg("clone")
        .arg("--recurse-submodules")
        .arg(url)
        .arg(&repo_name)
        .current_dir(parent_path);

    let output = diag::command_execution::execute_and_print_output_if_debug(&mut clone_cmd)
        .with_loc_context(|| format!("git clone失败，退出码: {}", -1))?;

    if !output.status.success() {
        return err_loc!("git clone失败");
    }

    info!("成功下载仓库到: {}", target_path.display());
    Ok(PathBuf::from(repo_name))
}

/// 校验并自动检出预设仓库，并更新仓库路径
fn ensure_repo_preset(repo_cfg: &mut RepoConfig, base: &Path) -> anyhow::Result<()> {
    let rel_path = &repo_cfg.path;

    // 检查rel_path是否为空，如果不为空再检查是否存在
    if !rel_path.as_os_str().is_empty() {
        let abs_path = base.join(rel_path);
        if abs_path.exists() {
            debug!("Repo exists: {}", abs_path.display());
            return Ok(());
        }
        if !repo_cfg.auto_clone {
            return err_loc!(
                "Repository path does not exist and auto_clone is disabled: {}",
                abs_path.display()
            );
        }
    } else if !repo_cfg.auto_clone {
        return err_loc!(
            "Repository path is empty and auto_clone is disabled for url: {}",
            repo_cfg.url
        );
    }

    match download_repo_from_url(&repo_cfg.url, base) {
        Ok(rel_path) => {
            info!("Repo downloaded to: {}", rel_path.display());
            repo_cfg.path = rel_path.clone();
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// 校验并自动检出所有需要的仓库
pub fn ensure_repositories(
    repo_configs: &mut [&mut RepoConfig],
    base: &Path,
) -> anyhow::Result<()> {
    for repo_cfg in repo_configs.iter_mut() {
        ensure_repo_preset(&mut **repo_cfg, base)?;
    }

    Ok(())
}

pub fn get_identification_name(repo_path: &Path, url: &str) -> anyhow::Result<String> {
    let parsing_path = repo_path;
    match conanfile::parse_package_name_from_repo(&parsing_path) {
        Ok(name) => Ok(name),
        Err(_e) => parse_repo_path_from_url(url)
            .ok_or_else(|| anyhow_loc!("无法从URL解析仓库名称: {}", url)),
    }
}

#[allow(dead_code)]
#[deprecated]
pub fn get_commit_hash(repo_dir: &Path) -> anyhow::Result<String> {
    let repo = git2::Repository::open(repo_dir).with_loc_context(|| "Failed to open git repo")?;
    let head = repo.head().with_loc_context(|| "Failed to get HEAD")?;
    let target = head
        .target()
        .ok_or_else(|| anyhow_loc!("HEAD has no target"))?;

    Ok(target.to_string())
}

#[cfg(test)]
mod tests {
    use super::ensure_repo_preset;
    use crate::repo_config::RepoConfig;
    use std::{fs, path::PathBuf};
    use uuid::Uuid;

    fn temp_test_dir(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../target")
            .join(format!("repo_debug_{}_{}", name, Uuid::new_v4()))
    }

    #[test]
    fn ensure_repo_preset_errors_when_auto_clone_disabled_and_path_empty() {
        let base_dir = temp_test_dir("auto_clone_disabled_empty");
        fs::create_dir_all(&base_dir).unwrap();
        let mut repo_cfg = RepoConfig {
            url: "https://example.com/example/repo.git".to_string(),
            auto_clone: false,
            ..Default::default()
        };

        let err = ensure_repo_preset(&mut repo_cfg, &base_dir).unwrap_err();
        assert!(
            err.to_string()
                .contains("Repository path is empty and auto_clone is disabled")
        );

        fs::remove_dir_all(base_dir).unwrap();
    }

    #[test]
    fn ensure_repo_preset_errors_when_auto_clone_disabled_and_path_missing() {
        let base_dir = temp_test_dir("auto_clone_disabled_missing");
        fs::create_dir_all(&base_dir).unwrap();
        let mut repo_cfg = RepoConfig {
            url: "https://example.com/example/repo.git".to_string(),
            path: PathBuf::from("missing_repo"),
            auto_clone: false,
            ..Default::default()
        };

        let err = ensure_repo_preset(&mut repo_cfg, &base_dir).unwrap_err();
        assert!(
            err.to_string()
                .contains("Repository path does not exist and auto_clone is disabled")
        );

        fs::remove_dir_all(base_dir).unwrap();
    }

    #[test]
    fn ensure_repo_preset_accepts_existing_path_when_auto_clone_disabled() {
        let base_dir = temp_test_dir("auto_clone_disabled_existing");
        let repo_dir = base_dir.join("existing_repo");
        fs::create_dir_all(&repo_dir).unwrap();
        let mut repo_cfg = RepoConfig {
            url: "https://example.com/example/repo.git".to_string(),
            path: PathBuf::from("existing_repo"),
            auto_clone: false,
            ..Default::default()
        };

        ensure_repo_preset(&mut repo_cfg, &base_dir).unwrap();
        assert_eq!(repo_cfg.path, PathBuf::from("existing_repo"));

        fs::remove_dir_all(base_dir).unwrap();
    }
}
