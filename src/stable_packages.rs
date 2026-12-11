use diag_trace::{LocContextExt, err_loc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;
use walkdir::WalkDir;

const MANIFEST: &str = "conanmanifest.txt";

/// 本地安装包清单的首行。Conan 用 `time.time()` 写入构建时刻，这里用纪元零点作为
/// 哨兵值：真实包不会等于它，所以人工扫描清单即可分辨来源。该差异仅供识别，
/// 代码不得据此分支；变更判断只依赖条目中的 MD5。
const LOCAL_MANIFEST_TIMESTAMP: &str = "0000000000";

/// A producer's install root and its CMake entry points, independent of consumer junctions.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PackageRoot {
    pub name: String,
    pub root: PathBuf,
    pub exports: Vec<PackageExport>,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd, Deserialize, Serialize)]
pub struct PackageExport {
    pub name: String,
    pub config: PathBuf,
}

/// An export selected by the central config after applying the local-package override.
#[derive(Debug, Eq, PartialEq)]
pub struct PackageBinding {
    pub package_name: String,
    pub root: PathBuf,
    pub export: PackageExport,
}

/// The package manifest already indexes its files, so discovery avoids walking the install tree.
pub fn discover_exports(root: &Path) -> anyhow::Result<Vec<PackageExport>> {
    let mut exports = Vec::new();
    for config in read_manifest(root)?.into_keys() {
        let Some(name) = config
            .file_name()
            .and_then(|file| file.to_str())
            .and_then(|file| {
                file.strip_suffix("Config.cmake")
                    .or_else(|| file.strip_suffix("-config.cmake"))
                    .filter(|name| !name.is_empty())
            })
        else {
            continue;
        };
        exports.push(PackageExport {
            name: name.to_owned(),
            config,
        });
    }
    exports.sort();
    Ok(exports)
}

/// Write the content digests of an install tree in Conan's `path: md5` entry format.
///
/// 首行保留 Conan 的数字时间戳形态，让清单在结构上仍是可解析的；但取值固定为纪元
/// 零点，真实包不可能出现该时间戳，因此打开清单即可分辨本地构建注入与远端缓存包。
pub fn write_manifest(root: &Path) -> anyhow::Result<()> {
    let path = root.join(MANIFEST);
    let mut files = BTreeMap::new();
    let mut buffer = vec![0; 64 * 1024];
    for entry in WalkDir::new(root) {
        let entry = entry?;
        if !entry.path().is_file() || entry.path() == path {
            continue;
        }
        let relative = entry.path().strip_prefix(root)?;
        let relative = relative
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("Non-UTF-8 manifest path '{}'", relative.display()))?
            .replace('\\', "/");
        validate_relative(Path::new(&relative))?;
        let mut file = File::open(entry.path())?;
        let mut digest = md5::Context::new();
        loop {
            let size = file.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            digest.consume(&buffer[..size]);
        }
        files.insert(relative, digest.finalize());
    }
    let mut manifest = format!("{LOCAL_MANIFEST_TIMESTAMP}\n");
    for (relative, digest) in &files {
        use std::fmt::Write;
        writeln!(manifest, "{relative}: {digest:x}")?;
    }
    let temporary = root.join(format!(".{MANIFEST}-{}", Uuid::new_v4()));
    let result = fs::write(&temporary, manifest).and_then(|()| fs::rename(&temporary, &path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.with_loc_context(|| format!("Failed to publish '{}'", path.display()))
}

fn validate_relative(path: &Path) -> anyhow::Result<()> {
    if path.as_os_str().is_empty()
        || path.to_string_lossy().contains([':', '\r', '\n'])
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return err_loc!("Invalid package-relative path '{}'", path.display());
    }
    Ok(())
}

/// 校验并解析清单。首行兼容两种来源：Conan 写入的浮点秒，以及本工具写入的 `LOCAL_MANIFEST_TIMESTAMP`。
///
/// 首行只用于确认文件仍是清单格式，解析结果直接丢弃：时间戳属于 Conan 的格式约定，
/// 本工具永远不管它的值。判断产物是否变化只看每个文件的 MD5——时间戳记录的是包生成
/// 时刻，内容更新时未必跟着变，用它判断变更既不准确也不可靠。
fn read_manifest(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, String>> {
    let path = root.join(MANIFEST);
    let contents = fs::read_to_string(&path)
        .with_loc_context(|| format!("Failed to read '{}'", path.display()))?;
    let mut lines = contents.lines();
    let header = lines.next().unwrap_or_default();
    if header.parse::<f64>().is_err() {
        return err_loc!("Invalid timestamp in '{}'", path.display());
    }
    let mut files = BTreeMap::new();
    for line in lines {
        let Some((relative, digest)) = line.rsplit_once(": ") else {
            return err_loc!("Invalid manifest entry '{}' in '{}'", line, path.display());
        };
        let relative = PathBuf::from(relative.replace('\\', "/"));
        validate_relative(&relative)?;
        if digest.len() != 32
            || !digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            || files
                .insert(relative, digest.to_ascii_lowercase())
                .is_some()
        {
            return err_loc!(
                "Invalid or duplicate entry '{}' in '{}'",
                line,
                path.display()
            );
        }
    }
    Ok(files)
}

#[cfg(windows)]
fn update_changed_files(
    previous_target: &Path,
    target: &Path,
    old: &BTreeMap<PathBuf, String>,
    new: &BTreeMap<PathBuf, String>,
) -> anyhow::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::time::SystemTime;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    let now = SystemTime::now();
    let physical_target = fs::canonicalize(target)?;
    // 本地更新 Conan 缓存与构建通常串行。频繁切换本地包和缓存包时，
    // 刷新所有差异会造成额外重编，因此只补偿同路径文件内容变化但
    // 修改时间没有前进的情况。新增和删除交给构建系统处理。
    for (relative, digest) in new {
        let Some(previous_digest) = old.get(relative) else {
            continue;
        };
        if previous_digest == digest {
            continue;
        }
        let previous_file = previous_target.join(relative);
        let previous_metadata = match fs::metadata(&previous_file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !previous_metadata.is_file() {
            continue;
        }
        let file = target.join(relative);
        let physical_file = match fs::canonicalize(&file) {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !physical_file.starts_with(&physical_target) {
            return err_loc!(
                "Manifest file '{}' points outside the package",
                file.display()
            );
        }
        let metadata = match fs::metadata(&physical_file) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() || metadata.modified()? > previous_metadata.modified()? {
            continue;
        }
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(&physical_file)
            .and_then(|handle| handle.set_modified(now))
            .with_loc_context(|| {
                format!(
                    "Failed to update the modification time of '{}'",
                    file.display()
                )
            })?;
    }
    for removed in old.keys().filter(|path| !new.contains_key(*path)) {
        log::debug!(
            "File removed from package '{}': {}",
            target.display(),
            removed.display()
        );
    }
    Ok(())
}

/// Deploy the selected exports and return the directories to inject into the CMake preset.
///
/// 目录不按构建配置分层：多配置包的一个产物根同时服务所有配置，切配置时路径保持不变，
/// 这样 `<pkg>_DIR` 无需重写。单配置依赖需要重新解析时由用户显式触发。
pub fn deploy(
    repo: &Path,
    packages: &[PackageBinding],
) -> anyhow::Result<Vec<crate::cmake_configure::CMakePackageConfig>> {
    #[cfg(windows)]
    {
        if packages.is_empty() {
            return Ok(Vec::new());
        }
        let directory = repo.join("build/conan_installed");
        fs::create_dir_all(&directory)?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("deployment.lock"))?;
        lock.lock()?;
        let mut junctions = BTreeMap::new();
        let bindings = packages
            .iter()
            .map(|package| {
                validate_relative(&package.export.config)?;
                let config = package.root.join(&package.export.config);
                if !config.is_file() {
                    return err_loc!("Missing CMake package config '{}'", config.display());
                }
                validate_directory_name(&package.package_name)?;
                let link = directory.join(&package.package_name);
                let key = link.to_string_lossy().to_ascii_lowercase();
                let entry = junctions
                    .entry(key)
                    .or_insert_with(|| (link.clone(), &package.root));
                if entry.1 != &package.root {
                    return err_loc!(
                        "Junction '{}' has conflicting targets '{}' and '{}'",
                        link.display(),
                        entry.1.display(),
                        package.root.display()
                    );
                }
                Ok(crate::cmake_configure::CMakePackageConfig {
                    name: package.export.name.clone(),
                    directory: entry
                        .0
                        .join(package.export.config.parent().unwrap_or(Path::new(""))),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        for (link, target) in junctions.into_values() {
            fs::create_dir_all(link.parent().expect("deployment path has a parent"))?;
            deploy_junction(&link, target)
                .with_loc_context(|| format!("Failed to deploy package at '{}'", link.display()))?;
        }
        Ok(bindings)
    }
    #[cfg(not(windows))]
    {
        let _ = repo;
        if !packages.is_empty() {
            return err_loc!("Stable CMake package deployment requires Windows junctions");
        }
        Ok(Vec::new())
    }
}

#[cfg(windows)]
fn validate_directory_name(name: &str) -> anyhow::Result<()> {
    // Names are path components, and dot-prefixed names are reserved for deployment internals.
    if name.is_empty()
        || name.starts_with('.')
        || name.ends_with('.')
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._+-".contains(&byte))
        || name.eq_ignore_ascii_case("deployment.lock")
    {
        return err_loc!("Invalid deployment directory name '{}'", name);
    }
    Ok(())
}

#[cfg(windows)]
fn deploy_junction(link: &Path, target: &Path) -> anyhow::Result<()> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
    let previous = match fs::symlink_metadata(link) {
        // read_link opens the reparse point itself, including when its target was removed.
        Ok(metadata) if metadata.file_attributes() & FILE_ATTRIBUTE_DIRECTORY != 0 => {
            Some(fs::read_link(link).with_loc_context(|| {
                format!(
                    "Refusing to replace '{}' without a directory link target",
                    link.display()
                )
            })?)
        }
        Ok(_) => {
            return err_loc!(
                "Refusing to replace a non-junction path '{}'",
                link.display()
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error.into()),
    };
    if let Some(old) = &previous {
        // Compare resolved paths only for target identity. CMake must receive the junction path.
        if old == target
            || fs::canonicalize(old)
                .ok()
                .is_some_and(|old| fs::canonicalize(target).is_ok_and(|new| old == new))
        {
            return Ok(());
        }
    }

    let new = read_manifest(target)?;
    if let Some(previous_target) = &previous {
        match read_manifest(previous_target) {
            Ok(old) => update_changed_files(previous_target, target, &old, &new)?,
            Err(error) => log::info!("Replacing junction without the old manifest: {error:#}"),
        }
    }

    // Keep the old junction as a sibling until the staged replacement has been published.
    let staged = link.with_extension(format!("new-{}", Uuid::new_v4()));
    let backup = link.with_extension(format!("old-{}", Uuid::new_v4()));
    junction::create(target, &staged)?;
    if previous.is_some() {
        if let Err(error) = fs::rename(link, &backup) {
            let _ = fs::remove_dir(&staged);
            return Err(error.into());
        }
    }
    if let Err(error) = fs::rename(&staged, link) {
        let _ = fs::remove_dir(&staged);
        if previous.is_some() {
            fs::rename(&backup, link).with_loc_context(|| {
                format!(
                    "Switch failed ({error}); restore the previous junction from '{}'",
                    backup.display()
                )
            })?;
        }
        return Err(error.into());
    }
    if previous.is_some() {
        if let Err(error) = fs::remove_dir(&backup) {
            log::warn!(
                "Could not remove junction backup '{}': {error}",
                backup.display()
            );
        }
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn multiple_exports_share_one_producer_junction() -> anyhow::Result<()> {
        let repo = std::env::temp_dir().join(format!("repo-debug-{}", Uuid::new_v4()));
        let root = repo.join("package");
        let packages: Vec<_> = ["cmake/AlphaConfig.cmake", "lib/cmake/BetaConfig.cmake"]
            .into_iter()
            .zip(["Alpha", "Beta"])
            .map(|(config, name)| PackageBinding {
                package_name: "example".into(),
                root: root.clone(),
                export: PackageExport {
                    name: name.into(),
                    config: config.into(),
                },
            })
            .collect();
        for package in &packages {
            let file = root.join(&package.export.config);
            fs::create_dir_all(file.parent().unwrap())?;
            fs::write(file, "")?;
        }
        write_manifest(&root)?;
        let bindings = deploy(&repo, &packages)?;
        let link = repo.join("build/conan_installed/example");
        assert_eq!(bindings[0].directory, link.join("cmake"));
        assert_eq!(bindings[1].directory, link.join("lib/cmake"));
        assert_eq!(fs::canonicalize(&link)?, fs::canonicalize(&root)?);
        assert_eq!(fs::read_dir(link.parent().unwrap())?.count(), 2);
        fs::remove_dir(&link)?;
        fs::remove_dir_all(&repo)?;
        Ok(())
    }

    #[test]
    fn junction_switch_touches_changed_files_with_older_or_equal_mtime() -> anyhow::Result<()> {
        let directory = std::env::temp_dir().join(format!("repo-debug-{}", Uuid::new_v4()));
        let old = directory.join("old");
        let new = directory.join("new");
        let link = directory.join("stable");
        fs::create_dir_all(&old)?;
        fs::create_dir_all(&new)?;
        fs::write(old.join("removed.h"), "old")?;
        fs::write(new.join("added.h"), "new")?;
        fs::write(old.join("same.h"), "same")?;
        fs::write(new.join("same.h"), "same")?;
        let older = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let later = older + std::time::Duration::from_secs(10);
        for (name, previous_time, new_time) in [
            ("changed.h", later, older),
            ("equal-time.h", older, older),
            ("later-time.h", older, later),
        ] {
            fs::write(old.join(name), "old")?;
            fs::write(new.join(name), "new")?;
            File::options()
                .write(true)
                .open(old.join(name))?
                .set_modified(previous_time)?;
            File::options()
                .write(true)
                .open(new.join(name))?
                .set_modified(new_time)?;
        }
        for name in ["added.h", "same.h"] {
            File::options()
                .write(true)
                .open(new.join(name))?
                .set_modified(older)?;
        }
        write_manifest(&old)?;
        write_manifest(&new)?;
        deploy_junction(&link, &old)?;
        assert_eq!(fs::metadata(link.join("changed.h"))?.modified()?, later);

        fs::write(new.join(MANIFEST), "malformed")?;
        assert!(deploy_junction(&link, &new).is_err());
        assert_eq!(fs::read_to_string(link.join("changed.h"))?, "old");
        write_manifest(&new)?;

        deploy_junction(&link, &new)?;
        assert_eq!(fs::read_to_string(link.join("changed.h"))?, "new");
        assert!(!link.join("removed.h").exists());
        let changed = fs::metadata(link.join("changed.h"))?.modified()?;
        assert!(changed > later);
        assert!(fs::metadata(link.join("equal-time.h"))?.modified()? > older);
        assert_eq!(fs::metadata(link.join("later-time.h"))?.modified()?, later);
        assert_eq!(fs::metadata(link.join("added.h"))?.modified()?, older);
        assert_eq!(fs::metadata(link.join("same.h"))?.modified()?, older);
        deploy_junction(&link, &new)?;
        assert_eq!(fs::metadata(link.join("changed.h"))?.modified()?, changed);

        fs::rename(&new, directory.join("removed-target"))?;
        deploy_junction(&link, &old)?;
        assert_eq!(fs::read_to_string(link.join("changed.h"))?, "old");
        fs::remove_dir(&link)?;
        fs::remove_dir_all(&directory)?;
        Ok(())
    }
}

#[cfg(test)]
mod manifest_tests {
    use super::*;

    fn create_install_tree(files: &[(&str, &str)]) -> anyhow::Result<PathBuf> {
        let root = std::env::temp_dir().join(format!("repo-debug-manifest-{}", Uuid::new_v4()));
        for (relative, contents) in files {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().expect("test file has a parent"))?;
            fs::write(&path, contents)?;
        }
        Ok(root)
    }

    #[test]
    fn written_manifest_marks_local_origin() -> anyhow::Result<()> {
        let root = create_install_tree(&[("cmake/WidgetConfig.cmake", "config")])?;
        write_manifest(&root)?;
        let contents = fs::read_to_string(root.join(MANIFEST))?;
        assert_eq!(
            contents,
            format!(
                "{LOCAL_MANIFEST_TIMESTAMP}\ncmake/WidgetConfig.cmake: {:x}\n",
                md5::compute("config")
            )
        );
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn reads_conan_and_local_manifests_alike() -> anyhow::Result<()> {
        let root = create_install_tree(&[("cmake/WidgetConfig.cmake", "config")])?;
        write_manifest(&root)?;
        let local = read_manifest(&root)?;
        assert_eq!(local.len(), 1);
        assert!(local.contains_key(Path::new("cmake/WidgetConfig.cmake")));

        // Conan 以 time.time() 写入首行，可能是浮点秒。
        let digest = local.values().next().expect("one entry").to_owned();
        fs::write(
            root.join(MANIFEST),
            format!("1665331843.337412\ncmake/WidgetConfig.cmake: {digest}\n"),
        )?;
        assert_eq!(read_manifest(&root)?, local);

        // 除时间戳外，首行必须是一条合法条目。
        fs::write(root.join(MANIFEST), "local-install\n")?;
        assert!(read_manifest(&root).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
