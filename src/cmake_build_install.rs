use crate::SharedError;
use crate::cmake_packages::{PackageExport, discover_exports, write_manifest};
use crate::{
    build_fix::{
        CommandErrorFixer, FixActionResult, FixContext,
        vcxproj_target_clean_first::VcxprojTargetCleanFirstFixer,
    },
    task::{CoreTask, TaskMeta},
};
use diag_trace::{self as diag, LocContextExt, anyhow_loc, err_loc, loc_context};
use log::{debug, info};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use walkdir::WalkDir;

pub struct BuildInstallInput {
    pub sccache_packages: Option<Vec<PathBuf>>,
    pub repo_path: PathBuf,
    pub build_config: String,
    pub need_install: bool,
    pub install_prefix: PathBuf,
    pub cmake_binary_dir: PathBuf,
    pub extra_options: Vec<String>,
    pub cmake_generator: String,
}

pub fn load_install_manifest_txt(binary_path: &Path) -> anyhow::Result<String> {
    let manifest_path = binary_path.join("install_manifest.txt");
    if !manifest_path.exists() {
        return err_loc!(
            "install_manifest.txt not found at '{}', skipping",
            manifest_path.display()
        );
    }
    fs::read_to_string(&manifest_path).with_loc_context(|| {
        format!(
            "Failed to read install_manifest.txt from '{}'",
            manifest_path.display()
        )
    })
}

fn supplement_other_cmake_config(build_path: &Path, build_config: &str) -> anyhow::Result<()> {
    if build_config == "Release" || build_config == "Debug" {
        return Ok(());
    }
    let install_manifest = load_install_manifest_txt(build_path)?;
    let build_config_suffix = format!("-{}.cmake", build_config.to_lowercase());
    let release_config_suffix = "-release.cmake";
    for line in install_manifest.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        if line.to_lowercase().ends_with(&build_config_suffix) {
            let src_path = Path::new(line);
            let file_name = src_path.file_name().ok_or_else(|| {
                anyhow_loc!("Failed to extract file name from '{}'", src_path.display())
            })?;
            let file_name_str = file_name.to_string_lossy();
            let base_name = &file_name_str[..file_name_str.len() - build_config_suffix.len()];
            let target_file = src_path
                .parent()
                .ok_or_else(|| {
                    anyhow_loc!("Failed to get parent directory of '{}'", src_path.display())
                })?
                .join(format!("{}{}", base_name, release_config_suffix));
            let mut context = fs::read_to_string(src_path).with_loc_context(|| {
                format!("Failed to read build config file '{}'", src_path.display())
            })?;
            context = context.replace(build_config, "Release");
            context = context.replace(&build_config.to_uppercase(), "RELEASE");
            let exist_context = if target_file.exists() {
                fs::read_to_string(&target_file).with_loc_context(|| {
                    format!(
                        "Failed to read existing release config file '{}'",
                        target_file.display()
                    )
                })?
            } else {
                String::new()
            };
            if exist_context != context {
                fs::write(&target_file, context).with_loc_context(|| {
                    format!(
                        "Failed to write release config file '{}'",
                        target_file.display()
                    )
                })?;
                debug!(
                    "Supplemented release config file '{}'",
                    target_file.display()
                );
            }
        }
    }
    Ok(())
}

/// The install tree and its CMake entry points produced by this task.
pub struct BuildInstallOutput {
    pub install_prefix: PathBuf,
    pub exports: Vec<PackageExport>,
}

/// Build options are native arguments; install intentionally uses its own command.
fn cmake_build_command(
    repo: &Path,
    binary: &Path,
    config: &str,
    options: &[String],
) -> std::process::Command {
    let mut command = std::process::Command::new("cmake");
    command
        .arg("--build")
        .arg(binary)
        .arg("--config")
        .arg(config)
        .args(options)
        .current_dir(repo);
    command
}

fn build_with_auto_fix(
    ms_build_path: &Result<PathBuf, SharedError>,
    rel_binary_prefix: &Path,
    build_config: &str,
    repo_path: &Path,
    extra_options: &[String],
    cmake_generator: &str,
    sccache_packages: Option<&[PathBuf]>,
    vs_dev_env: &crate::vs_dev_env::VsDevEnv,
) -> anyhow::Result<()> {
    let mut ctx = FixContext {
        repo_path,
        rel_binary_prefix,
        build_config,
        attempt: 0,
        max_attempts: 32,
    };
    let mut fixers: Vec<Box<dyn CommandErrorFixer>> = Vec::new();
    if cmake_generator.contains("Visual Studio") {
        fixers.push(Box::new(VcxprojTargetCleanFirstFixer::new(&ms_build_path)?));
        if sccache_packages.is_some() {
            crate::msbuild_sccache::prepare(&repo_path.join(rel_binary_prefix))?;
        }
    }
    loop {
        if ctx.attempt >= ctx.max_attempts {
            return err_loc!(
                "Auto-fix attempts reached limit ({}) for repo '{}'",
                ctx.max_attempts,
                ctx.repo_path.display()
            );
        }
        let mut build_cmd = cmake_build_command(
            ctx.repo_path,
            ctx.rel_binary_prefix,
            ctx.build_config,
            extra_options,
        );
        vs_dev_env.apply_to_ninja_command(cmake_generator, &mut build_cmd)?;
        if cmake_generator.contains("Visual Studio") {
            build_cmd.env("RepoDebugSccache", if sccache_packages.is_some() { "true" } else { "false" });
            if sccache_packages.is_some() {
                // Direct 命中时也要让 MSBuild 记录头文件依赖，供下次增量构建使用。
                build_cmd.env("SCCACHE_MSVC_FILE_TRACKER", "1");
            }
        }
        // 每次重试都只修改本仓的子进程环境，避免并行任务串用包目录。
        if let Some(packages) = sccache_packages {
            let source = std::path::absolute(repo_path)?;
            let binary = std::path::absolute(repo_path.join(rel_binary_prefix))?;
            let mut roots = vec![source, binary];
            build_cmd.env("SCCACHE_PCH_BASEDIRS", std::env::join_paths(&roots)?);
            for package in packages {
                roots.push(std::path::absolute(package)?);
            }
            build_cmd.env("SCCACHE_BASEDIRS", std::env::join_paths(roots)?);
        }
        let build_result = diag::command_execution::execute_and_print_output_force(&mut build_cmd);
        match build_result {
            Ok(_) => return Ok(()),
            Err(e) => {
                let Some(source) = e.get_expected() else {
                    return Err(diag::add_loc_context(
                        e,
                        "Build failed with unexpected error",
                    ));
                };
                ctx.attempt += 1;
                let mut handled = false;
                for fixer in &mut fixers {
                    match fixer.try_fix(&source, &mut ctx) {
                        Ok(FixActionResult::Applied) => {
                            info!(
                                "Applied by fixer '{}', retry build",
                                std::any::type_name_of_val(&**fixer)
                            );
                            handled = true;
                            break;
                        }
                        Ok(FixActionResult::NotHandled) => continue,
                        Err(fix_err) => {
                            info!(
                                "Fixer '{}' returned fatal error: {}",
                                std::any::type_name_of_val(&**fixer),
                                fix_err
                            );
                            return Err(fix_err);
                        }
                    }
                }
                if !handled {
                    return Err(diag::add_loc_context(
                        e,
                        "No fixer handled this failure, return original build error",
                    ));
                }
            }
        }
    }
}

/// 重新安装前，仅清理被 Git 忽略的已安装头文件（扩展名以 h 开头）。
/// 头文件复制时会保留源文件的修改时间，旧副本可能因此被 CMake 的时间戳检查跳过。
/// 生成的包配置文件必须保留，避免重建后修改时间变化，触发下游重新配置或编译。
///
/// 已弃用：测试发现安装前的清理流程存在问题，暂时停用并保留实现。
#[allow(dead_code)]
#[loc_context(format!(
    "Failed to clean Git-ignored files from install directory '{}'",
    install_prefix.display()
))]
fn clean_ignored_install_files(
    repo_path: &Path,
    install_prefix: &Path,
    binary_dir: &Path,
) -> anyhow::Result<()> {
    let install_dir = match install_prefix.canonicalize() {
        Ok(dir) => dir,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let repo_dir = repo_path.canonicalize()?;
    let relative = install_dir
        .strip_prefix(&repo_dir)
        .with_loc_context(|| "Install directory is outside the repository")?;
    if relative.as_os_str().is_empty() {
        return err_loc!("Install directory is the repository root");
    }

    let build_dir = binary_dir.canonicalize()?;
    if build_dir.starts_with(&install_dir) {
        return err_loc!("Cleaning the install directory could remove CMake build files");
    }

    let mut headers = Vec::new();
    for entry in WalkDir::new(&install_dir) {
        let entry = entry?;
        if !entry.file_type().is_file() {
            continue;
        }
        let is_header = entry
            .path()
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.to_ascii_lowercase().starts_with('h'));
        if is_header {
            headers.push(entry.path().strip_prefix(&repo_dir)?.to_path_buf());
        }
    }
    if headers.is_empty() {
        return Ok(());
    }
    // Literal pathspecs keep special characters in file names from expanding
    // the cleanup scope. -X preserves tracked and non-ignored headers.
    let mut command = std::process::Command::new("git");
    command
        .args(["--literal-pathspecs", "clean", "-fX", "--"])
        .args(&headers)
        .current_dir(repo_path);
    diag::command_execution::execute_and_print_output_if_debug(&mut command)?;
    Ok(())
}

fn build_and_install(
    repo_config: &BuildInstallInput,
    ms_build_path: &Result<PathBuf, SharedError>,
    vs_dev_env: &crate::vs_dev_env::VsDevEnv,
) -> anyhow::Result<Option<BuildInstallOutput>> {
    let repo_path = &repo_config.repo_path;
    let rel_binary_prefix = pathdiff::diff_paths(&repo_config.cmake_binary_dir, &repo_path)
        .ok_or_else(|| anyhow_loc!("Failed to get relative binary dir"))?;
    let build_started = std::time::Instant::now();
    build_with_auto_fix(
        ms_build_path,
        &rel_binary_prefix,
        &repo_config.build_config,
        &repo_path,
        &repo_config.extra_options,
        &repo_config.cmake_generator,
        repo_config.sccache_packages.as_deref(),
        vs_dev_env,
    )?;
    debug!(
        "Build for '{}' took {:?}",
        repo_path.display(),
        build_started.elapsed()
    );

    if repo_config.need_install {
        let cpp_build_config = &repo_config.build_config;
        fn cmake_install(
            cpp_build_config: &str,
            work_dir: &Path,
            binary_dir: &Path,
        ) -> anyhow::Result<()> {
            let mut install_cmd = std::process::Command::new("cmake");
            install_cmd
                .arg("--install")
                .arg(&binary_dir)
                .arg("--config")
                .arg(cpp_build_config)
                .current_dir(work_dir);
            diag::command_execution::execute_and_print_output_if_debug(&mut install_cmd)
                .with_loc_context(|| {
                    format!("CMake install failed in directory '{}'", work_dir.display())
                })?;
            Ok(())
        }
        // 已弃用：测试发现清理流程存在问题，安装时跳过此步骤。
        // if let Err(error) = clean_ignored_install_files(
        //     repo_path,
        //     &repo_config.install_prefix,
        //     &repo_config.cmake_binary_dir,
        // ) {
        //     log::warn!("Continuing installation: {error:#}");
        // }
        cmake_install(&cpp_build_config, &repo_path, &rel_binary_prefix)?;
        supplement_other_cmake_config(&repo_config.cmake_binary_dir, &repo_config.build_config)?;
        write_manifest(&repo_config.install_prefix).with_loc_context(|| {
            format!(
                "Failed to generate manifest for '{}'",
                repo_config.install_prefix.display()
            )
        })?;
        let exports = discover_exports(&repo_config.install_prefix)?;
        Ok(Some(BuildInstallOutput {
            install_prefix: repo_config.install_prefix.clone(),
            exports,
        }))
    } else {
        Ok(None)
    }
}

fn get_ms_build_path() -> anyhow::Result<PathBuf> {
    let program_files = std::env::var_os("ProgramFiles(x86)")
        .or_else(|| std::env::var_os("ProgramFiles"))
        .ok_or_else(|| {
            anyhow_loc!("Neither ProgramFiles(x86) nor ProgramFiles environment variable is set")
        })?;
    let vs_where_path = PathBuf::from(program_files)
        .join("Microsoft Visual Studio")
        .join("Installer")
        .join("vswhere.exe");
    if !vs_where_path.exists() {
        return err_loc!("vswhere.exe not found at '{}'", vs_where_path.display());
    }
    let vs_where_output = std::process::Command::new(&vs_where_path)
        .args([
            "-latest",
            "-requires",
            "Microsoft.Component.MSBuild",
            "-find",
            r"MSBuild\**\Bin\MSBuild.exe",
        ])
        .output()
        .with_loc_context(|| format!("Failed to execute '{}'", vs_where_path.display()))?;
    vs_where_output
        .status
        .success()
        .then(|| ())
        .ok_or_else(|| {
            anyhow_loc!(
                "vswhere.exe failed with code {}: {}",
                vs_where_output.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&vs_where_output.stderr)
            )
        })?;
    let ms_build_path_str = String::from_utf8(vs_where_output.stdout)
        .with_loc_context(|| format!("Failed to parse output of '{}'", vs_where_path.display()))?;
    let ms_build_path = PathBuf::from(ms_build_path_str.trim());
    if !ms_build_path.exists() {
        return err_loc!("MSBuild.exe not found at '{}'", ms_build_path.display());
    }
    Ok(ms_build_path)
}

pub struct BuildInstallTask {
    ms_build_path: Result<PathBuf, SharedError>,
    vs_dev_env: Rc<crate::vs_dev_env::VsDevEnv>,
}

impl BuildInstallTask {
    pub fn new(vs_dev_env: Rc<crate::vs_dev_env::VsDevEnv>) -> Self {
        Self {
            ms_build_path: get_ms_build_path()
                .map_err(anyhow::Error::into_boxed_dyn_error)
                .map_err(SharedError::from),
            vs_dev_env,
        }
    }
}

impl TaskMeta for BuildInstallTask {
    fn id(&self) -> &'static str {
        "build_install"
    }
}

impl CoreTask for BuildInstallTask {
    type Input<'a> = BuildInstallInput;
    type Output = Option<BuildInstallOutput>;

    fn execute<'a>(&self, input: Self::Input<'a>) -> anyhow::Result<Self::Output> {
        build_and_install(&input, &self.ms_build_path, &self.vs_dev_env)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_cleanup_only_deletes_ignored_headers_inside_the_prefix() {
        let repo = std::env::temp_dir().join(format!("repo_debug_clean_{}", uuid::Uuid::new_v4()));
        let prefix = repo.join("out/install");
        let binary = repo.join("build");
        fs::create_dir_all(&prefix).unwrap();
        fs::create_dir_all(&binary).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(output.status.success(), "{:?}", output);
        };
        git(&["init", "--quiet"]);
        fs::write(
            repo.join(".gitignore"),
            "*.h\n*.hpp\n*.hxx\n*.cmake\n*.lib\n",
        )
        .unwrap();
        fs::write(prefix.join("tracked.h"), "").unwrap();
        git(&[
            "update-index",
            "--add",
            "--cacheinfo",
            "100644,e69de29bb2d1d6434b8b29ae775ad8c2e48c5391,out/install/tracked.h",
        ]);
        fs::write(prefix.join("remove.h"), "").unwrap();
        fs::write(prefix.join("keep.txt"), "").unwrap();
        fs::create_dir_all(prefix.join("include/nested")).unwrap();
        for file in [
            "include/nested/remove.hpp",
            "remove.hxx",
            "CodecConfig.cmake",
            "codec.lib",
        ] {
            fs::write(prefix.join(file), "").unwrap();
        }
        let config_modified = fs::metadata(prefix.join("CodecConfig.cmake"))
            .unwrap()
            .modified()
            .unwrap();
        fs::write(repo.join("outside.h"), "").unwrap();

        assert!(clean_ignored_install_files(&repo, &repo, &binary).is_err());
        assert!(clean_ignored_install_files(&repo, &prefix, &prefix).is_err());
        clean_ignored_install_files(&repo, &prefix, &binary).unwrap();
        assert!(!prefix.join("remove.h").exists());
        assert!(prefix.join("tracked.h").exists());
        assert!(prefix.join("keep.txt").exists());
        assert!(!prefix.join("include/nested/remove.hpp").exists());
        assert!(!prefix.join("remove.hxx").exists());
        assert!(prefix.join("codec.lib").exists());
        assert_eq!(
            fs::metadata(prefix.join("CodecConfig.cmake"))
                .unwrap()
                .modified()
                .unwrap(),
            config_modified
        );
        assert!(repo.join("outside.h").exists());
        fs::remove_dir_all(repo).unwrap();
    }

    #[test]
    fn install_output_discovery_lists_only_package_entry_points() {
        let prefix =
            std::env::temp_dir().join(format!("repo_debug_packages_{}", uuid::Uuid::new_v4()));
        let package_dir = prefix.join("lib/cmake");
        fs::create_dir_all(&package_dir).unwrap();
        write_manifest(&prefix).unwrap();
        assert!(discover_exports(&prefix).unwrap().is_empty());
        for file in [
            "CodecConfig.cmake",
            "widgets-config.cmake",
            "CodecConfigVersion.cmake",
            "CodecTargets.cmake",
        ] {
            fs::write(package_dir.join(file), "").unwrap();
        }

        write_manifest(&prefix).unwrap();
        fs::write(package_dir.join("UnlistedConfig.cmake"), "").unwrap();
        let packages = discover_exports(&prefix).unwrap();
        assert_eq!(
            packages
                .iter()
                .map(|package| package.name.as_str())
                .collect::<Vec<_>>(),
            ["Codec", "widgets"]
        );
        assert!(packages.iter().all(|package| prefix.join(&package.config).parent() == Some(package_dir.as_path())));
        fs::remove_dir_all(&prefix).unwrap();
    }

    #[test]
    fn build_command_preserves_native_arguments() {
        let args = |options: &[String]| {
            cmake_build_command(Path::new("repo"), Path::new("build"), "Debug", options)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(args(&[]), ["--build", "build", "--config", "Debug"]);
        assert_eq!(
            args(&[
                "--parallel".into(),
                "4".into(),
                "--target".into(),
                "target with spaces".into()
            ]),
            [
                "--build",
                "build",
                "--config",
                "Debug",
                "--parallel",
                "4",
                "--target",
                "target with spaces"
            ]
        );
    }
}
