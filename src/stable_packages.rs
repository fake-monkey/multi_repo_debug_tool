use diag_trace::{LocContextExt, err_loc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;
use walkdir::WalkDir;

const MANIFEST: &str = "conanmanifest.txt";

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

/// Write Conan-compatible content digests at the producer, where the install tree is complete.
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
    let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let mut manifest = format!("{timestamp}\n");
    for (relative, digest) in files {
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

fn read_manifest(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, String>> {
    let path = root.join(MANIFEST);
    let contents = fs::read_to_string(&path)
        .with_loc_context(|| format!("Failed to read '{}'", path.display()))?;
    let mut lines = contents.lines();
    lines
        .next()
        .unwrap_or_default()
        .parse::<u64>()
        .with_loc_context(|| format!("Invalid timestamp in '{}'", path.display()))?;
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
    target: &Path,
    old: &BTreeMap<PathBuf, String>,
    new: &BTreeMap<PathBuf, String>,
) -> anyhow::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_WRITE_ATTRIBUTES: u32 = 0x100;
    let now = SystemTime::now();
    let physical_target = fs::canonicalize(target)?;
    for (relative, digest) in new {
        if old.get(relative) == Some(digest) {
            continue;
        }
        let file = target.join(relative);
        if !fs::canonicalize(&file)?.starts_with(&physical_target) {
            return err_loc!(
                "Manifest file '{}' points outside the package",
                file.display()
            );
        }
        fs::OpenOptions::new()
            .access_mode(FILE_WRITE_ATTRIBUTES)
            .open(&file)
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
pub fn deploy(
    repo: &Path,
    build_config: &str,
    packages: &[PackageBinding],
) -> anyhow::Result<Vec<crate::cmake_configure::CMakePackageConfig>> {
    #[cfg(windows)]
    {
        if packages.is_empty() {
            return Ok(Vec::new());
        }
        let configuration_id = format!("{:x}", md5::compute(build_config.as_bytes()));
        let directory = repo
            .join("build/conan_installed")
            .join(configuration_id);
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
        let _ = (repo, build_config);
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
    if let Some(old) = &previous {
        match read_manifest(old) {
            Ok(old) => update_changed_files(target, &old, &new)?,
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
        let bindings = deploy(&repo, "Debug", &packages)?;
        let link = repo.join("build/conan_installed/a603905470e2a5b8c13e96b579ef0dba/example");
        assert_eq!(bindings[0].directory, link.join("cmake"));
        assert_eq!(bindings[1].directory, link.join("lib/cmake"));
        assert_eq!(fs::canonicalize(&link)?, fs::canonicalize(&root)?);
        assert_eq!(fs::read_dir(link.parent().unwrap())?.count(), 2);
        fs::remove_dir(&link)?;
        fs::remove_dir_all(&repo)?;
        Ok(())
    }

    #[test]
    fn junction_switch_only_touches_new_and_changed_files() -> anyhow::Result<()> {
        let directory = std::env::temp_dir().join(format!("repo-debug-{}", Uuid::new_v4()));
        let old = directory.join("old");
        let new = directory.join("new");
        let link = directory.join("stable");
        fs::create_dir_all(&old)?;
        fs::create_dir_all(&new)?;
        fs::write(old.join("removed.h"), "old")?;
        fs::write(old.join("changed.h"), "old")?;
        fs::write(new.join("changed.h"), "new")?;
        fs::write(new.join("added.h"), "new")?;
        fs::write(old.join("same.h"), "same")?;
        fs::write(new.join("same.h"), "same")?;
        let older = UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        for name in ["changed.h", "added.h", "same.h"] {
            File::options()
                .write(true)
                .open(new.join(name))?
                .set_modified(older)?;
        }
        write_manifest(&old)?;
        write_manifest(&new)?;
        deploy_junction(&link, &old)?;

        fs::write(new.join(MANIFEST), "malformed")?;
        assert!(deploy_junction(&link, &new).is_err());
        assert_eq!(fs::read_to_string(link.join("changed.h"))?, "old");
        write_manifest(&new)?;

        deploy_junction(&link, &new)?;
        assert_eq!(fs::read_to_string(link.join("changed.h"))?, "new");
        assert!(!link.join("removed.h").exists());
        let changed = fs::metadata(link.join("changed.h"))?.modified()?;
        assert!(changed > older);
        assert!(fs::metadata(link.join("added.h"))?.modified()? > older);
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
