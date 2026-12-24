use crate::HashType;
use crate::cmake_packages::PackageBinding;
use crate::cmake_presets::{self, CMakePresets, ConfigurePreset};
use crate::task::{IncrementalTask, TaskMeta};
use diag_trace::{self as diag, LocContextExt, err_loc, loc_context};
use log::{debug, info};
use path_absolutize::Absolutize;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::rc::Rc;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// 从 CMakeCache.txt 中解析 CMAKE_PROJECT_NAME 变量值
/// 传入 CMake 二进制目录（通常为 "${sourceDir}/build"），从其中的
/// CMakeCache.txt 提取 `CMAKE_PROJECT_NAME` 的值。
fn parse_cmake_project_name_from_cache(build_dir: &Path) -> anyhow::Result<String> {
    let cache_path = build_dir.join("CMakeCache.txt");
    let content = fs::read_to_string(&cache_path)
        .with_loc_context(|| format!("Failed to read '{}'", cache_path.display()))?;

    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(rest) = line.strip_prefix("CMAKE_PROJECT_NAME:") {
            if let Some(eq_pos) = rest.find('=') {
                let value = &rest[eq_pos + 1..];
                let value = value.trim().trim_matches('"');
                if !value.is_empty() {
                    return Ok(value.to_string());
                }
            }
        }
    }
    return err_loc!("CMAKE_PROJECT_NAME not found in '{}'", cache_path.display());
}

struct DevPresetUpdateResult {
    has_launcher: bool,
    preset_hash: HashType,
    binary_dir: PathBuf,
    install_dir: PathBuf,
    dev_preset_name: String,
    cmake_generator: String,
}

struct DevPresetBaseUpdateResult {
    has_launcher: bool,
    preset_hash: HashType,
    /// 匹配的 CMake preset 中的 `binaryDir` 原始字符串，缺省时取默认值。
    /// 由 `prepare_dev_preset` 展开宏并转换为相对仓库根目录的路径。
    binary_dir: String,
    /// 匹配的 CMake preset 中的 `CMAKE_INSTALL_PREFIX` 原始字符串，缺省时取默认值。
    /// 由 `prepare_dev_preset` 展开宏并转换为相对仓库根目录的路径。
    install_dir: String,
    cmake_generator: String,
}

fn convert_to_cmake_path(path: &Path) -> anyhow::Result<String> {
    let abs_path = path
        .absolutize()
        .map(|p| p.to_path_buf())
        .with_loc_context(|| format!("Failed to absolutize path '{}'", path.display()))?;

    let mut full_path = abs_path.to_string_lossy().to_string();
    full_path = full_path.replace("\\", "/");
    Ok(full_path)
}

fn resolve_repo_relative_preset_path(
    source_dir: &Path,
    preset_path: &str,
) -> anyhow::Result<PathBuf> {
    let source_dir = source_dir
        .absolutize()
        .map(|path| path.to_path_buf())
        .with_loc_context(|| {
            format!(
                "Failed to absolutize source directory '{}'",
                source_dir.display()
            )
        })?;
    if preset_path.contains("$env{") || preset_path.contains("$penv{") {
        return err_loc!(
            "Environment variable macros are not supported in preset path '{}'",
            preset_path
        );
    }

    let expanded_path = preset_path.replace("${sourceDir}", &source_dir.to_string_lossy());
    if contains_preset_macro(&expanded_path) {
        return err_loc!(
            "Unsupported unresolved macro in preset path '{}'",
            preset_path
        );
    }

    let path = PathBuf::from(expanded_path);
    let absolute_path = if path.is_absolute() {
        path
    } else {
        source_dir.join(path)
    };
    let absolute_path = absolute_path
        .absolutize()
        .map(|path| path.to_path_buf())
        .with_loc_context(|| {
            format!(
                "Failed to absolutize preset path: original='{}', resolved='{}'",
                preset_path,
                absolute_path.display()
            )
        })?;

    let relative_path = pathdiff::diff_paths(&absolute_path, &source_dir);
    let Some(relative_path) = relative_path.filter(|path| !path.is_absolute()) else {
        return err_loc!(
            "Failed to make preset path relative to repo root: original='{}', resolved='{}', repo='{}'",
            preset_path,
            absolute_path.display(),
            source_dir.display()
        );
    };
    Ok(relative_path)
}

fn contains_preset_macro(value: &str) -> bool {
    value.match_indices('$').any(|(idx, _)| {
        let rest = &value[idx + 1..];
        let Some(open_brace) = rest.find('{') else {
            return false;
        };
        rest[..open_brace]
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
    })
}

#[loc_context(format!(
    "Failed to update dev preset from base for repo '{}'",
    repo_path.display()
))]
fn prepare_dev_preset(
    repo_path: &Path,
    build_config: &str,
    cmake_generator_keyword: &str,
    conan_toolchain_path: Option<&Path>,
    dependencies: &[CMakePackageConfig],
) -> anyhow::Result<DevPresetUpdateResult> {
    let (mut presets, mut user_presets) = cmake_presets::parse_cmake_presets(&repo_path)?;
    prepare_base_preset_candidates(&mut presets, &user_presets)?;
    let dev_preset_name = String::from(DEV_PRESET_NAME);

    let dev_idx = if let Some(idx) = user_presets
        .configure_presets
        .iter()
        .position(|p| p.borrow().name == dev_preset_name)
    {
        idx
    } else {
        let new_preset = ConfigurePreset::new_with_name(&dev_preset_name);
        user_presets
            .configure_presets
            .push(std::cell::RefCell::new(new_preset));
        user_presets.configure_presets.len() - 1
    };

    let original_preset = user_presets.configure_presets[dev_idx]
        .try_borrow()
        .with_loc_context(|| {
            format!(
                "Failed to borrow user preset '{}' immutably",
                dev_preset_name
            )
        })?
        .clone();

    debug!(
        "Using/created user preset '{}' (index: {}) for build config {}",
        original_preset.name, dev_idx, build_config
    );

    let DevPresetBaseUpdateResult {
        has_launcher,
        preset_hash,
        binary_dir: raw_binary_dir,
        install_dir: raw_install_dir,
        cmake_generator,
    } = update_dev_preset_from_base(
        &presets,
        &mut user_presets,
        dev_idx,
        build_config,
        cmake_generator_keyword,
        conan_toolchain_path,
        dependencies,
    )?;

    let binary_dir = resolve_repo_relative_preset_path(repo_path, &raw_binary_dir)
        .with_loc_context(|| "Failed to resolve preset field 'binaryDir'")?;
    let install_dir = resolve_repo_relative_preset_path(repo_path, &raw_install_dir)
        .with_loc_context(|| "Failed to resolve preset field 'CMAKE_INSTALL_PREFIX'")?;

    let changed = {
        let updated_preset = user_presets.configure_presets[dev_idx]
            .try_borrow()
            .with_loc_context(|| {
                format!(
                    "Failed to borrow user preset '{}' immutably",
                    dev_preset_name
                )
            })?;
        original_preset != *updated_preset
    };

    if changed {
        cmake_presets::save_cmake_user_presets(&repo_path, &user_presets)?;
        debug!(
            "Updated CMake user presets saved to '{}'",
            repo_path.join("CMakeUserPresets.json").display()
        );
    } else {
        debug!("No changes to CMake user presets, no need to save");
    }

    Ok(DevPresetUpdateResult {
        has_launcher,
        preset_hash,
        binary_dir,
        install_dir,
        dev_preset_name,
        cmake_generator,
    })
}

const DEV_PRESET_NAME: &str = "multi_repo_dev_config";
const DEFAULT_BINARY_DIR: &str = "${sourceDir}/build";
const DEFAULT_INSTALL_DIR: &str = "${sourceDir}/install";

fn prepare_base_preset_candidates(
    presets: &mut CMakePresets,
    user_presets: &CMakePresets,
) -> anyhow::Result<()> {
    let mut user_candidates = Vec::new();
    for preset_cell in &user_presets.configure_presets {
        let preset = preset_cell
            .try_borrow()
            .with_loc_context(|| "Failed to borrow CMake user preset")?;
        if preset.name != DEV_PRESET_NAME {
            user_candidates.push(RefCell::new(preset.clone()));
        }
    }

    presets.configure_presets.splice(0..0, user_candidates);
    cmake_presets::expand_cmake_preset_inheritance(&presets.configure_presets)
}

fn update_dev_preset_from_base(
    presets: &CMakePresets,
    user_presets: &mut CMakePresets,
    dev_idx: usize,
    build_config: &str,
    cmake_generator_keyword: &str,
    toolchain_file: Option<&Path>,
    dependencies: &[CMakePackageConfig],
) -> anyhow::Result<DevPresetBaseUpdateResult> {
    let mut dev_preset = user_presets.configure_presets[dev_idx]
        .try_borrow_mut()
        .with_loc_context(|| "Failed to borrow user preset mutably")?;

    let priority_idx = dev_preset.inherits.as_ref().and_then(|v| {
        if !v.is_empty() {
            presets
                .configure_presets
                .iter()
                .position(|p| p.borrow().name == v[0])
        } else {
            None
        }
    });

    let base_idx = find_based_preset(presets, build_config, cmake_generator_keyword, priority_idx)?;
    debug!(
        "Base preset for '{}' is '{}' (index: {})",
        dev_preset.name,
        presets.configure_presets[base_idx].borrow().name,
        base_idx
    );
    let base_preset = presets.configure_presets[base_idx]
        .try_borrow()
        .with_loc_context(|| "Failed to borrow base preset")?;
    let cmake_generator = base_preset
        .generator
        .clone()
        .ok_or_else(|| diag::anyhow_loc!("Base preset generator is missing"))?;
    let base_install_prefix = base_preset
        .cache_variables
        .as_ref()
        .and_then(|variables| variables.get("CMAKE_INSTALL_PREFIX"));
    let inherited_install_dir = match base_install_prefix {
        None | Some(Value::Null) => None,
        Some(Value::String(path)) => Some(path.as_str()),
        Some(_) => return err_loc!("Base preset CMAKE_INSTALL_PREFIX must be a string"),
    };
    let binary_dir = base_preset
        .binary_dir
        .as_deref()
        .unwrap_or(DEFAULT_BINARY_DIR);
    let install_dir = inherited_install_dir.unwrap_or(DEFAULT_INSTALL_DIR);

    dev_preset.inherits = Some(vec![base_preset.name.clone()]);
    // Write missing paths into the generated preset so CMake and downstream tasks agree.
    dev_preset.binary_dir = if base_preset.binary_dir.is_none() {
        Some(binary_dir.to_string())
    } else {
        None
    };

    let cache_var = dev_preset.cache_variables.get_or_insert_with(BTreeMap::new);
    if inherited_install_dir.is_none() {
        cache_var.insert("CMAKE_INSTALL_PREFIX".to_string(), install_dir.into());
    } else {
        cache_var.remove("CMAKE_INSTALL_PREFIX");
    }
    cache_var.insert(
        "CMAKE_CONFIGURATION_TYPES".to_string(),
        Value::String(build_config.to_string()),
    );
    cache_var.insert(
        "CMAKE_BUILD_TYPE".to_string(),
        Value::String(build_config.to_string()),
    );

    if cmake_generator.contains("Ninja") {
        cache_var.insert(
            "CMAKE_EXPORT_COMPILE_COMMANDS".to_string(),
            Value::String("ON".to_string()),
        );
    } else {
        cache_var.remove("CMAKE_EXPORT_COMPILE_COMMANDS");
    }

    if let Some(toolchain_file) = toolchain_file {
        cache_var.insert(
            "CMAKE_TOOLCHAIN_FILE".to_string(),
            convert_to_cmake_path(toolchain_file)?.into(),
        );
    } else {
        cache_var.remove("CMAKE_TOOLCHAIN_FILE");
    }

    let keys_to_remove: Vec<String> = cache_var
        .keys()
        .filter(|k| k.ends_with("_DIR"))
        .cloned()
        .collect();
    for key in keys_to_remove {
        cache_var.remove(&key);
    }

    // 已知限制：`find_package(Foo)` 只读取精确的 `Foo_DIR`，而这里的名字取自
    // `<name>Config.cmake` 的文件名。消费方写法与文件名大小写不一致时注入不生效：
    // Windows 下可能悄悄回落到 toolchain 中的 Conan 缓存包（来源错误却不报错），
    // Linux 的文件系统大小写敏感，则直接找不到包。
    let mut package_dirs = std::collections::BTreeMap::new();
    for package in dependencies {
        let directory = convert_to_cmake_path(&package.directory)?;
        if let Some(previous) = package_dirs.insert(&package.name, directory.clone()) {
            if previous != directory {
                return err_loc!(
                    "CMake package '{}' is exported by both '{}' and '{}'",
                    package.name,
                    previous,
                    directory
                );
            }
        }
    }
    for (name, directory) in package_dirs {
        cache_var.insert(format!("{}_DIR", name), directory.into());
    }

    Ok(DevPresetBaseUpdateResult {
        has_launcher: [&*base_preset, &*dev_preset].iter().any(|preset| {
            preset.cache_variables.as_ref().is_some_and(|vars| vars.contains_key("CMAKE_CXX_COMPILER_LAUNCHER"))
        }),
        preset_hash: hash_value(&(&*base_preset, &*dev_preset)),
        binary_dir: binary_dir.to_string(),
        install_dir: install_dir.to_string(),
        cmake_generator,
    })
}

fn check_preset_conditions(
    preset: &ConfigurePreset,
    build_config: &str,
    cmake_generator_keyword: &str,
) -> bool {
    let has_matching_generator = preset
        .generator
        .as_ref()
        .map(|generator| generator.contains(cmake_generator_keyword))
        .unwrap_or(false);
    if !has_matching_generator {
        return false;
    }
    let cache_vars = match &preset.cache_variables {
        Some(vars) => vars,
        None => return false,
    };
    let has_matching_configuration_type = cache_vars
        .get("CMAKE_CONFIGURATION_TYPES")
        .and_then(|v| v.as_str())
        .is_some_and(|config_types| {
            config_types
                .split(';')
                .any(|config_type| config_type == build_config)
        });
    let has_matching_build_type = cache_vars
        .get("CMAKE_BUILD_TYPE")
        .and_then(|v| v.as_str())
        .is_some_and(|build_type| build_type == build_config);

    has_matching_configuration_type || has_matching_build_type
}

fn find_based_preset(
    presets: &CMakePresets,
    build_config: &str,
    cmake_generator_keyword: &str,
    priority_preset: Option<usize>,
) -> anyhow::Result<usize> {
    if priority_preset.is_some_and(|idx| {
        presets.configure_presets.get(idx).map_or(false, |p| {
            check_preset_conditions(&p.borrow(), build_config, cmake_generator_keyword)
        })
    }) {
        return Ok(priority_preset.unwrap());
    }
    for (idx, preset_cell) in presets.configure_presets.iter().enumerate() {
        let preset = preset_cell.borrow();
        if check_preset_conditions(&preset, build_config, cmake_generator_keyword) {
            return Ok(idx);
        }
    }
    return err_loc!(
        "No suitable CMake preset found for config '{}'. Required: generator containing '{}' and either CMAKE_CONFIGURATION_TYPES containing '{}' or CMAKE_BUILD_TYPE equal to '{}'",
        build_config,
        cmake_generator_keyword,
        build_config,
        build_config
    );
}

fn cmake_configure(
    repo_config: &CMakeConfigureInfo,
    packages: &[PackageBinding],
    previous: &anyhow::Result<CMakeConfigureFingerprint>,
    vs_dev_env: &crate::vs_dev_env::VsDevEnv,
) -> anyhow::Result<(CMakeConfigureOutput, CMakeConfigureFingerprint)> {
    let repo_path = &repo_config.repo_path;
    let cpp_build_config = repo_config.build_config.as_str();
    let dependencies = packages
        .iter()
        .map(|package| {
            Ok(CMakePackageConfig {
                name: package.export.name.clone(),
                directory: package.config_directory()?,
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let update_result = prepare_dev_preset(
        &repo_path,
        &cpp_build_config,
        &repo_config.cmake_generator_keyword,
        repo_config.conan_toolchain_path.as_deref(),
        &dependencies,
    )?;

    let dev_preset_name = &update_result.dev_preset_name;
    let cmake_binary_dir = repo_path
        .join(&update_result.binary_dir)
        .absolutize()
        .map(|path| path.to_path_buf())
        .with_loc_context(|| {
            format!(
                "Failed to absolutize CMake binary directory '{}' for repo '{}'",
                update_result.binary_dir.display(),
                repo_path.display()
            )
        })?;
    let mut fingerprint = CMakeConfigureFingerprint::new(
        &update_result,
        &dependencies,
        repo_config,
        previous.as_ref().ok(),
    );
    let cache = fs::read_to_string(cmake_binary_dir.join("CMakeCache.txt")).unwrap_or_default();
    // 中断缓存可能丢失，launcher 的归属必须随实际构建目录保存。
    let owned = cache.lines().any(|line| line == "REPO_DEBUG_SCCACHE:INTERNAL=ON");
    let launcher = cache.lines().find_map(|line| {
        line.strip_prefix("CMAKE_CXX_COMPILER_LAUNCHER:")?.split_once('=').map(|(_, value)| value)
    });
    if fingerprint.sccache && (update_result.has_launcher || launcher.is_some_and(|value| !owned || value != "sccache")
        || repo_config.extra_options.iter().any(|arg| arg.contains("CMAKE_CXX_COMPILER_LAUNCHER"))
        || std::env::var_os("CMAKE_CXX_COMPILER_LAUNCHER").is_some()) {
        log::warn!("Preserving existing CMAKE_CXX_COMPILER_LAUNCHER in {}", repo_path.display());
        fingerprint.sccache = false;
    }
    let mut mode = fingerprint.mode(
        previous.as_ref().ok(),
        repo_config,
        cmake_binary_dir.join("CMakeCache.txt").is_file(),
    );
    if mode == ConfigureMode::Skip && (owned != fingerprint.sccache || (owned && launcher.is_none())) {
        mode = ConfigureMode::Configure;
    }
    debug!(
        "CMake configuration for '{}': {mode:?}",
        repo_path.display()
    );
    if mode != ConfigureMode::Skip {
        let mut configure_cmd = std::process::Command::new("cmake");
        configure_cmd
            .arg(format!("--preset={}", dev_preset_name))
            .arg("-Wno-dev")
            .current_dir(&repo_path);
        if mode == ConfigureMode::Fresh {
            configure_cmd.arg("--fresh");
        }
        if fingerprint.sccache {
            configure_cmd.args(["-DCMAKE_CXX_COMPILER_LAUNCHER=sccache", "-DREPO_DEBUG_SCCACHE:INTERNAL=ON"]);
        } else if owned {
            if launcher == Some("sccache") && !update_result.has_launcher {
                configure_cmd.arg("-UCMAKE_CXX_COMPILER_LAUNCHER");
            }
            configure_cmd.arg("-UREPO_DEBUG_SCCACHE");
        }
        let extra_args = &repo_config.extra_options;
        if !extra_args.is_empty() {
            configure_cmd.args(extra_args);
        }
        vs_dev_env.apply_to_ninja_command(&update_result.cmake_generator, &mut configure_cmd)?;
        diag::command_execution::print_command_force(&configure_cmd);
        let status = configure_cmd
            .status()
            .with_loc_context(|| "Failed to execute cmake command")?;
        if !status.success() {
            return err_loc!("CMake configure failed for repo '{}'", repo_path.display());
        }
        info!(
            "CMake configure completed successfully for repo '{}'",
            repo_path.display()
        );
    }

    let install_prefix = repo_path
        .join(&update_result.install_dir)
        .absolutize()
        .map(|path| path.to_path_buf())
        .with_loc_context(|| {
            format!(
                "Failed to absolutize CMake install directory '{}' for repo '{}'",
                update_result.install_dir.display(),
                repo_path.display()
            )
        })?;
    if !cmake_binary_dir.join("CMakeCache.txt").is_file() {
        return err_loc!(
            "No CMake cache in '{}'. Run repo_debug with --cmake to configure it.",
            cmake_binary_dir.display()
        );
    }
    let project_name = parse_cmake_project_name_from_cache(&cmake_binary_dir)?;
    let output = CMakeConfigureOutput {
        use_sccache: fingerprint.sccache,
        cmake_project_name: project_name,
        install_prefix,
        cmake_binary_dir,
        cmake_generator: update_result.cmake_generator,
    };
    Ok((output, fingerprint))
}

pub struct CMakeConfigureInfo {
    pub sccache: bool,
    pub repo_path: PathBuf,
    pub build_config: String,
    pub need_cmake: bool,
    pub need_cmake_fresh: bool,
    pub conan_toolchain_path: Option<PathBuf>,
    pub conan_toolchain_hash: Option<HashType>,
    pub extra_options: Vec<String>,
    pub cmake_generator_keyword: String,
}

/// A package entry point supplied by a dependency's install tree.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, serde::Deserialize, serde::Serialize)]
pub struct CMakePackageConfig {
    pub name: String,
    pub directory: PathBuf,
}

pub struct CMakeConfigureInput {
    pub repo_config: CMakeConfigureInfo,
    pub dependencies: Vec<PackageBinding>,
}

pub struct CMakeConfigureOutput {
    pub use_sccache: bool,
    pub cmake_project_name: String,
    pub install_prefix: PathBuf,
    pub cmake_binary_dir: PathBuf,
    pub cmake_generator: String,
}

pub struct CMakeConfigureTask {
    vs_dev_env: Rc<crate::vs_dev_env::VsDevEnv>,
}

impl CMakeConfigureTask {
    pub fn new(vs_dev_env: Rc<crate::vs_dev_env::VsDevEnv>) -> Self {
        Self { vs_dev_env }
    }
}

impl TaskMeta for CMakeConfigureTask {
    fn id(&self) -> &'static str {
        "cmake_configure"
    }
}

fn hash_value(value: &impl Hash) -> HashType {
    let mut hasher = DefaultHasher::new();
    value.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, PartialEq, Eq)]
enum ConfigureMode {
    Skip,
    Configure,
    Fresh,
}

#[derive(Serialize, Deserialize)]
pub struct CMakeConfigureFingerprint {
    #[serde(default)]
    sccache: bool,
    executing_cmake_hash: HashType,
    executing_fresh_hash: HashType,
    conan_toolchain_hash: HashType,
}

impl CMakeConfigureFingerprint {
    fn new(
        preset: &DevPresetUpdateResult,
        dependencies: &[CMakePackageConfig],
        config: &CMakeConfigureInfo,
        previous: Option<&Self>,
    ) -> Self {
        // 包目录已体现在预设里。只有包名集合参与 Fresh 判断，遍历顺序不应触发刷新。
        let names: BTreeSet<_> = dependencies.iter().map(|package| &package.name).collect();
        // 中断续跑可能跳过已完成的安装任务，此时沿用旧指纹，不从磁盘推断安装结果。
        let conan_toolchain_hash = config
            .conan_toolchain_hash
            .or_else(|| previous.map(|old| old.conan_toolchain_hash))
            .unwrap_or_default();
        Self {
            executing_cmake_hash: hash_value(&(preset.preset_hash, &config.extra_options)),
            sccache: config.sccache && preset.cmake_generator.contains("Ninja"),
            executing_fresh_hash: hash_value(&(names, &preset.cmake_generator)),
            conan_toolchain_hash,
        }
    }

    fn mode(
        &self,
        previous: Option<&Self>,
        config: &CMakeConfigureInfo,
        cache_exists: bool,
    ) -> ConfigureMode {
        if config.need_cmake_fresh {
            return ConfigureMode::Fresh;
        }
        // 缺少比较基准时先用普通配置建立指纹，保留已有的 CMake 缓存。
        let Some(old) = previous else {
            return ConfigureMode::Configure;
        };
        if self.executing_fresh_hash != old.executing_fresh_hash
            || self.conan_toolchain_hash != old.conan_toolchain_hash
        {
            ConfigureMode::Fresh
        } else if config.need_cmake
            || self.sccache != old.sccache
            || !cache_exists
            || self.executing_cmake_hash != old.executing_cmake_hash
        {
            ConfigureMode::Configure
        } else {
            ConfigureMode::Skip
        }
    }
}

impl IncrementalTask for CMakeConfigureTask {
    type Input<'a> = CMakeConfigureInput;
    type Output = CMakeConfigureOutput;
    type Fingerprint = CMakeConfigureFingerprint;

    fn execute(
        &self,
        input: Self::Input<'_>,
        last_fingerprint: &anyhow::Result<Self::Fingerprint>,
    ) -> anyhow::Result<(Self::Output, Self::Fingerprint)> {
        cmake_configure(
            &input.repo_config,
            &input.dependencies,
            last_fingerprint,
            &self.vs_dev_env,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_repo(name: &str) -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("cmake_presets")
            .join(name)
    }

    fn create_test_preset_repo(binary_dir: &str, install_dir: &str) -> PathBuf {
        let repo_dir = std::env::temp_dir().join(format!(
            "repo_debug_prepare_dev_preset_{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&repo_dir).unwrap();
        let presets = serde_json::json!({
            "version": 7,
            "configurePresets": [
                {
                    "name": "base",
                    "generator": "Visual Studio 17 2022",
                    "binaryDir": binary_dir,
                    "cacheVariables": {
                        "CMAKE_INSTALL_PREFIX": install_dir,
                        "CMAKE_CONFIGURATION_TYPES": "Debug;Release"
                    }
                }
            ]
        });
        fs::write(
            repo_dir.join("CMakePresets.json"),
            serde_json::to_string_pretty(&presets).unwrap(),
        )
        .unwrap();
        repo_dir
    }

    fn test_config(repo: &Path) -> CMakeConfigureInfo {
        CMakeConfigureInfo {
            repo_path: repo.into(),
            build_config: "Debug".into(),
            need_cmake: false,
            need_cmake_fresh: false,
            conan_toolchain_path: None,
            conan_toolchain_hash: Some(1),
            extra_options: Vec::new(),
            sccache: false,
            cmake_generator_keyword: "Visual Studio".into(),
        }
    }

    #[test]
    fn launcher_switch_reconfigures_once_per_transition() -> anyhow::Result<()> {
        use ConfigureMode::*;
        let repo = create_test_preset_repo("build", "install");
        let mut config = test_config(&repo);
        let mut preset = prepare_dev_preset(&repo, "Debug", "Visual Studio", None, &[])?;
        for generator in ["Ninja", "Ninja Multi-Config"] {
            preset.cmake_generator = generator.into();
            let off = CMakeConfigureFingerprint::new(&preset, &[], &config, None);
            config.sccache = true;
            let on = CMakeConfigureFingerprint::new(&preset, &[], &config, Some(&off));
            assert_eq!(on.mode(Some(&off), &config, true), Configure);
            assert_eq!(on.mode(Some(&on), &config, true), Skip);
            config.sccache = false;
            assert_eq!(off.mode(Some(&on), &config, true), Configure);
        }
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn configuration_tracks_preset_options_packages_and_toolchain() -> anyhow::Result<()> {
        use ConfigureMode::*;
        let repo = create_test_preset_repo("build", "install");
        let mut config = test_config(&repo);
        let make = |config: &CMakeConfigureInfo, packages: &[CMakePackageConfig]| {
            let preset = prepare_dev_preset(
                &repo,
                "Debug",
                "Visual Studio",
                config.conan_toolchain_path.as_deref(),
                packages,
            )?;
            Ok::<_, anyhow::Error>(CMakeConfigureFingerprint::new(
                &preset, packages, config, None,
            ))
        };
        let package = |name: &str, dir: &str| CMakePackageConfig {
            name: name.into(),
            directory: repo.join(dir),
        };
        let packages = [package("A", "a"), package("B", "b")];
        let first = make(&config, &packages)?;
        assert!(serde_json::from_str::<CMakeConfigureFingerprint>("{}").is_err());
        assert_eq!(first.mode(None, &config, true), Configure);
        assert_eq!(first.mode(None, &config, false), Configure);
        let previous = Some(&first);
        let reversed = make(&config, &[package("B", "b"), package("A", "a")])?;
        assert_eq!(reversed.mode(previous, &config, true), Skip);
        assert_eq!(reversed.mode(previous, &config, false), Configure);
        let moved = make(&config, &[package("A", "other"), package("B", "b")])?;
        assert_eq!(moved.mode(previous, &config, true), Configure);
        let fewer = make(&config, &packages[..1])?;
        assert_eq!(fewer.mode(previous, &config, true), Fresh);
        assert_eq!(first.mode(Some(&fewer), &config, true), Fresh);
        config.need_cmake = true;
        assert_eq!(first.mode(previous, &config, true), Configure);
        assert_eq!(fewer.mode(previous, &config, true), Fresh);
        config.need_cmake = false;
        config.need_cmake_fresh = true;
        assert_eq!(first.mode(None, &config, true), Fresh);
        assert_eq!(first.mode(previous, &config, true), Fresh);
        config.need_cmake_fresh = false;
        config.extra_options.push("-DFOO=1".into());
        assert_eq!(
            make(&config, &packages)?.mode(previous, &config, true),
            Configure
        );
        config.extra_options.clear();
        let path = repo.join("CMakePresets.json");
        let base = fs::read_to_string(&path)?;
        fs::write(&path, base.replace("Debug;Release", "Debug;Release;Other"))?;
        assert_eq!(
            make(&config, &packages)?.mode(previous, &config, true),
            Configure
        );
        fs::write(&path, base.replace("17 2022", "16 2019"))?;
        assert_eq!(
            make(&config, &packages)?.mode(previous, &config, true),
            Fresh
        );
        let toolchain = repo.join("toolchain.cmake");
        config.conan_toolchain_path = Some(toolchain.clone());
        fs::write(&toolchain, "set(X 1)")?;
        let before = make(&config, &packages)?;
        fs::write(&toolchain, "set(X 2)")?;
        assert_eq!(
            make(&config, &packages)?.mode(Some(&before), &config, true),
            Skip
        );
        config.conan_toolchain_hash = Some(2);
        assert_eq!(
            make(&config, &packages)?.mode(Some(&before), &config, true),
            Fresh
        );
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    #[ignore = "requires CMake and the Visual Studio 17 2022 generator"]
    fn real_cmake_reuses_and_refreshes_the_build_tree() -> anyhow::Result<()> {
        let repo = create_test_preset_repo("build", "install");
        let config = test_config(&repo);
        fs::write(
            repo.join("CMakeLists.txt"),
            r#"cmake_minimum_required(VERSION 3.24)
project(Probe NONE)
file(APPEND "${CMAKE_SOURCE_DIR}/runs" "x")
if(DEFINED Probe_DIR)
    find_package(Probe CONFIG REQUIRED)
endif()
"#,
        )?;
        fs::write(repo.join("ProbeConfig.cmake"), "")?;
        let packages = [PackageBinding {
            root: repo.clone(),
            export: crate::cmake_packages::PackageExport {
                name: "Probe".into(),
                config: "ProbeConfig.cmake".into(),
            },
        }];
        let env = crate::vs_dev_env::VsDevEnv::new();
        let run = |deps: &[PackageBinding], last| {
            cmake_configure(&config, deps, &last, &env).map(|(_, fp)| fp)
        };
        let fp = run(&[], Err(anyhow::anyhow!("no history")))?;
        let fp = run(&[], Ok(fp))?;
        assert_eq!(fs::read_to_string(repo.join("runs"))?, "x");
        let cache = repo.join("build/CMakeCache.txt");
        fs::remove_file(&cache)?;
        let fp = run(&[], Ok(fp))?;
        assert_eq!(fs::read_to_string(repo.join("runs"))?, "xx");
        let fp = run(&packages, Ok(fp))?;
        assert!(fs::read_to_string(&cache)?.contains("Probe_DIR:"));
        run(&[], Ok(fp))?;
        assert!(!fs::read_to_string(&cache)?.contains("Probe_DIR:"));
        assert_eq!(fs::read_to_string(repo.join("runs"))?, "xxxx");
        fs::remove_dir_all(repo)?;
        Ok(())
    }

    #[test]
    fn exported_packages_drive_preset_bindings() {
        let repo = create_test_preset_repo("build", "install");
        let package = |name: &str, dir: &str| CMakePackageConfig {
            name: name.to_owned(),
            directory: repo.join(dir),
        };
        let prepare = |packages: &[CMakePackageConfig]| {
            prepare_dev_preset(&repo, "Debug", "Visual Studio", None, packages)
        };

        let initial = [package("Codec", "codec"), package("widgets", "widgets")];
        prepare(&initial).unwrap();
        let (_, user_presets) = cmake_presets::parse_cmake_presets(&repo).unwrap();
        let dev = user_presets
            .configure_presets
            .iter()
            .find(|preset| preset.borrow().name == DEV_PRESET_NAME)
            .unwrap()
            .borrow();
        let vars = dev.cache_variables.as_ref().unwrap();
        for package in &initial {
            let key = format!("{}_DIR", package.name);
            let directory = convert_to_cmake_path(&package.directory).unwrap();
            assert_eq!(
                serde_json::to_value(&vars[&key]).unwrap(),
                serde_json::json!(directory)
            );
        }

        prepare(&[]).unwrap();
        let (_, cleared) = cmake_presets::parse_cmake_presets(&repo).unwrap();
        let preset = cleared
            .configure_presets
            .iter()
            .find(|preset| preset.borrow().name == DEV_PRESET_NAME)
            .unwrap()
            .borrow();
        let variables = preset.cache_variables.as_ref().unwrap();
        assert!(!variables.contains_key("Codec_DIR"));
        assert!(!variables.contains_key("widgets_DIR"));

        let duplicate = [package("Codec", "codec"), package("Codec", "codec")];
        assert!(prepare(&duplicate).is_ok());
        let conflict = [package("Codec", "codec"), package("Codec", "other")];
        let error = prepare(&conflict).err().unwrap();
        assert!(format!("{error:#}").contains("is exported by both"));
        fs::remove_dir_all(&repo).unwrap();
    }

    #[test]
    fn find_based_preset_prefers_expanded_user_preset_without_mutating_user_presets() {
        let (mut presets, user_presets) =
            cmake_presets::parse_cmake_presets(&fixture_repo("user_priority")).unwrap();

        let original_user_candidate = user_presets.configure_presets[0].borrow();
        assert_eq!(original_user_candidate.name, "user-candidate");
        assert!(original_user_candidate.generator.is_none());
        assert_eq!(
            original_user_candidate.binary_dir.as_deref(),
            Some("${sourceDir}/build/user")
        );
        assert!(original_user_candidate.cache_variables.is_none());
        drop(original_user_candidate);

        prepare_base_preset_candidates(&mut presets, &user_presets).unwrap();

        assert_eq!(presets.configure_presets[0].borrow().name, "user-candidate");
        assert!(
            presets
                .configure_presets
                .iter()
                .all(|preset| preset.borrow().name != DEV_PRESET_NAME)
        );

        let user_candidate = presets.configure_presets[0].borrow();
        assert_eq!(
            user_candidate.generator.as_deref(),
            Some("Visual Studio 17 2022")
        );
        assert_eq!(
            user_candidate.binary_dir.as_deref(),
            Some("${sourceDir}/build/user")
        );
        assert!(user_candidate.cache_variables.is_some());
        drop(user_candidate);

        let base_idx = find_based_preset(&presets, "Debug", "Visual Studio", None).unwrap();
        assert_eq!(
            presets.configure_presets[base_idx].borrow().name,
            "user-candidate"
        );

        let original_user_candidate = user_presets.configure_presets[0].borrow();
        assert!(original_user_candidate.generator.is_none());
        assert_eq!(
            original_user_candidate.binary_dir.as_deref(),
            Some("${sourceDir}/build/user")
        );
        assert!(original_user_candidate.cache_variables.is_none());
    }

    #[test]
    fn check_preset_conditions_accepts_matching_cmake_build_type() {
        let mut preset = ConfigurePreset::new_with_name("single-config");
        preset.generator = Some("Visual Studio 17 2022".to_string());
        preset.binary_dir = Some("${sourceDir}/build".to_string());
        preset.cache_variables = Some(BTreeMap::from([
            (
                "CMAKE_INSTALL_PREFIX".to_string(),
                Value::String("${sourceDir}/install".to_string()),
            ),
            (
                "CMAKE_BUILD_TYPE".to_string(),
                Value::String("Debug".to_string()),
            ),
        ]));

        assert!(check_preset_conditions(&preset, "Debug", "Visual Studio"));
        assert!(!check_preset_conditions(
            &preset,
            "Release",
            "Visual Studio"
        ));
    }

    #[test]
    fn check_preset_conditions_accepts_configured_ninja_generator() {
        let mut preset = ConfigurePreset::new_with_name("ninja");
        preset.generator = Some("Ninja Multi-Config".to_string());
        preset.binary_dir = Some("${sourceDir}/build".to_string());
        preset.cache_variables = Some(BTreeMap::from([
            (
                "CMAKE_INSTALL_PREFIX".to_string(),
                Value::String("${sourceDir}/install".to_string()),
            ),
            (
                "CMAKE_CONFIGURATION_TYPES".to_string(),
                Value::String("Debug;Release".to_string()),
            ),
        ]));

        assert!(check_preset_conditions(&preset, "Debug", "Ninja"));
        assert!(!check_preset_conditions(&preset, "Debug", "Visual Studio"));
    }

    #[test]
    fn update_dev_preset_uses_base_directories_without_overriding_them() {
        let (mut presets, mut user_presets) =
            cmake_presets::parse_cmake_presets(&fixture_repo("user_priority")).unwrap();
        let dev_idx = user_presets
            .configure_presets
            .iter()
            .position(|preset| preset.borrow().name == DEV_PRESET_NAME)
            .unwrap();
        user_presets.configure_presets[dev_idx]
            .borrow_mut()
            .inherits = Some(vec!["user-candidate".to_string()]);
        prepare_base_preset_candidates(&mut presets, &user_presets).unwrap();

        let result = update_dev_preset_from_base(
            &presets,
            &mut user_presets,
            dev_idx,
            "Debug",
            "Visual Studio",
            None,
            &[],
        )
        .unwrap();

        assert_eq!(result.binary_dir, "${sourceDir}/build/user");
        assert_eq!(result.install_dir, "${sourceDir}/install");
        let dev_preset = user_presets.configure_presets[dev_idx].borrow();
        assert!(dev_preset.binary_dir.is_none());
        assert!(
            !dev_preset
                .cache_variables
                .as_ref()
                .unwrap()
                .contains_key("CMAKE_INSTALL_PREFIX")
        );
    }

    #[test]
    fn update_dev_preset_fills_missing_directories_independently() {
        for (has_binary_dir, has_install_dir) in [(false, false), (true, false), (false, true)] {
            let (presets, mut user_presets) =
                cmake_presets::parse_cmake_presets(&fixture_repo("without_user")).unwrap();
            {
                let mut base = presets.configure_presets[0].borrow_mut();
                base.binary_dir = has_binary_dir.then(|| "custom-build".to_string());
                let cache = base.cache_variables.as_mut().unwrap();
                if has_install_dir {
                    cache.insert("CMAKE_INSTALL_PREFIX".to_string(), "custom-install".into());
                } else {
                    cache.remove("CMAKE_INSTALL_PREFIX");
                }
            }
            user_presets
                .configure_presets
                .push(RefCell::new(ConfigurePreset::new_with_name(
                    DEV_PRESET_NAME,
                )));
            let dev_idx = user_presets.configure_presets.len() - 1;
            let result = update_dev_preset_from_base(
                &presets,
                &mut user_presets,
                dev_idx,
                "Debug",
                "Visual Studio",
                None,
                &[],
            )
            .unwrap();

            assert_eq!(
                result.binary_dir,
                if has_binary_dir {
                    "custom-build"
                } else {
                    DEFAULT_BINARY_DIR
                }
            );
            assert_eq!(
                result.install_dir,
                if has_install_dir {
                    "custom-install"
                } else {
                    DEFAULT_INSTALL_DIR
                }
            );
            let dev = user_presets.configure_presets[dev_idx].borrow();
            assert_eq!(
                dev.binary_dir.as_deref(),
                (!has_binary_dir).then_some(DEFAULT_BINARY_DIR)
            );
            assert_eq!(
                dev.cache_variables
                    .as_ref()
                    .unwrap()
                    .get("CMAKE_INSTALL_PREFIX")
                    .and_then(Value::as_str),
                (!has_install_dir).then_some(DEFAULT_INSTALL_DIR)
            );
        }
    }

    #[test]
    fn update_dev_preset_toggles_native_compile_commands_export_with_generator() {
        let (mut presets, mut user_presets) =
            cmake_presets::parse_cmake_presets(&fixture_repo("without_user")).unwrap();
        presets.configure_presets[0].borrow_mut().generator = Some("Ninja".to_string());
        let mut dev_preset = ConfigurePreset::new_with_name(DEV_PRESET_NAME);
        dev_preset.inherits = Some(vec!["base".to_string()]);
        user_presets
            .configure_presets
            .push(RefCell::new(dev_preset));
        let dev_idx = user_presets.configure_presets.len() - 1;
        prepare_base_preset_candidates(&mut presets, &user_presets).unwrap();

        update_dev_preset_from_base(
            &presets,
            &mut user_presets,
            dev_idx,
            "Debug",
            "Ninja",
            None,
            &[],
        )
        .unwrap();

        assert_eq!(
            user_presets.configure_presets[dev_idx]
                .borrow()
                .cache_variables
                .as_ref()
                .unwrap()
                .get("CMAKE_EXPORT_COMPILE_COMMANDS"),
            Some(&Value::String("ON".to_string()))
        );

        presets.configure_presets[0].borrow_mut().generator =
            Some("Visual Studio 17 2022".to_string());
        update_dev_preset_from_base(
            &presets,
            &mut user_presets,
            dev_idx,
            "Debug",
            "Visual Studio",
            None,
            &[],
        )
        .unwrap();

        assert!(
            !user_presets.configure_presets[dev_idx]
                .borrow()
                .cache_variables
                .as_ref()
                .unwrap()
                .contains_key("CMAKE_EXPORT_COMPILE_COMMANDS")
        );
    }

    #[test]
    fn prepare_dev_preset_returns_repo_relative_directories() {
        let repo_dir = create_test_preset_repo(
            "${sourceDir}/out/build/debug",
            "${sourceDir}/out/install/debug",
        );

        let result = prepare_dev_preset(&repo_dir, "Debug", "Visual Studio", None, &[]).unwrap();

        assert_eq!(result.binary_dir, PathBuf::from("out/build/debug"));
        assert_eq!(result.install_dir, PathBuf::from("out/install/debug"));
        assert!(repo_dir.join("CMakeUserPresets.json").is_file());
        fs::remove_dir_all(repo_dir).unwrap();
    }

    #[test]
    fn resolves_plain_relative_preset_path_from_repo_root() {
        let repo_dir = std::env::temp_dir().join(format!(
            "repo_debug_relative_preset_path_{}",
            uuid::Uuid::new_v4()
        ));

        let resolved = resolve_repo_relative_preset_path(&repo_dir, "out/../build/debug").unwrap();

        assert_eq!(resolved, PathBuf::from("build/debug"));
    }

    #[test]
    fn resolves_same_volume_external_absolute_path_with_parent_components() {
        let unique = uuid::Uuid::new_v4();
        let parent_dir = std::env::temp_dir().join(format!("repo_debug_path_parent_{unique}"));
        let repo_dir = parent_dir.join("repo");
        let external_dir = parent_dir.join("external");

        let resolved =
            resolve_repo_relative_preset_path(&repo_dir, external_dir.to_str().unwrap()).unwrap();

        assert_eq!(resolved, PathBuf::from("..").join("external"));
    }

    #[cfg(windows)]
    #[test]
    fn rejects_cross_volume_absolute_preset_path() {
        let error = resolve_repo_relative_preset_path(Path::new(r"C:\repo"), r"D:\external\build")
            .err()
            .expect("cross-volume path should fail");

        let message = format!("{error:?}");
        assert!(message.contains("Failed to make preset path relative to repo root"));
        assert!(message.contains(r"D:\external\build"));
        assert!(message.contains(r"C:\repo"));
    }

    #[test]
    fn unsupported_preset_macros_fail_before_saving_user_presets() {
        for (binary_dir, install_dir, expected_message) in [
            (
                "$env{BUILD_ROOT}/build",
                "${sourceDir}/install",
                "Environment variable macros are not supported",
            ),
            (
                "$penv{BUILD_ROOT}/build",
                "${sourceDir}/install",
                "Environment variable macros are not supported",
            ),
            (
                "${sourceDir}/build",
                "${sourceParentDir}/install",
                "Unsupported unresolved macro",
            ),
        ] {
            let repo_dir = create_test_preset_repo(binary_dir, install_dir);

            let error = prepare_dev_preset(&repo_dir, "Debug", "Visual Studio", None, &[])
                .err()
                .expect("unsupported macro should fail");

            assert!(format!("{error:?}").contains(expected_message));
            assert!(!repo_dir.join("CMakeUserPresets.json").exists());
            fs::remove_dir_all(repo_dir).unwrap();
        }
    }

    #[test]
    fn path_resolution_failure_does_not_modify_existing_user_presets() {
        let repo_dir = create_test_preset_repo("$env{BUILD_ROOT}/build", "${sourceDir}/install");
        let user_presets_path = repo_dir.join("CMakeUserPresets.json");
        let original_content = r#"{
  "version": 7,
  "configurePresets": [
    {
      "name": "multi_repo_dev_config",
      "inherits": "base"
    }
  ]
}
"#;
        fs::write(&user_presets_path, original_content).unwrap();

        assert!(prepare_dev_preset(&repo_dir, "Debug", "Visual Studio", None, &[]).is_err());

        assert_eq!(
            fs::read_to_string(&user_presets_path).unwrap(),
            original_content
        );
        fs::remove_dir_all(repo_dir).unwrap();
    }

    #[test]
    fn reads_project_name_from_prepared_binary_directory() {
        let repo_dir = std::env::temp_dir().join(format!(
            "repo_debug_cmake_configure_{}",
            uuid::Uuid::new_v4()
        ));
        let binary_dir = repo_dir.join("out").join("build").join("debug");
        fs::create_dir_all(&binary_dir).unwrap();
        fs::write(
            binary_dir.join("CMakeCache.txt"),
            "CMAKE_PROJECT_NAME:STATIC=fixture_project\n",
        )
        .unwrap();

        let relative =
            resolve_repo_relative_preset_path(&repo_dir, "${sourceDir}/out/build/debug").unwrap();
        let resolved = repo_dir.join(relative);

        assert_eq!(resolved, binary_dir);
        assert_eq!(
            parse_cmake_project_name_from_cache(&resolved).unwrap(),
            "fixture_project"
        );
        fs::remove_dir_all(repo_dir).unwrap();
    }
}
