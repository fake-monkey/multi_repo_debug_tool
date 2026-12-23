use diag_trace::{LocContextExt, err_loc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use uuid::Uuid;
use walkdir::WalkDir;

const MANIFEST: &str = "conanmanifest.txt";

/// 本地安装包清单的首行。Conan 用 `time.time()` 写入构建时刻，这里用纪元零点作为
/// 哨兵值：真实包不会等于它，所以人工扫描清单即可分辨来源。该差异仅供识别，
/// 代码不得据此分支。
const LOCAL_MANIFEST_TIMESTAMP: &str = "0000000000";

/// A producer's install root and its CMake entry points.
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

/// A local export selected for injection into a consumer preset.
#[derive(Debug, Eq, PartialEq)]
pub struct PackageBinding {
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

impl PackageBinding {
    pub fn config_directory(&self) -> anyhow::Result<PathBuf> {
        // 缓存的导出路径可能已失效。提前报错，避免 CMake 静默回退到缓存包。
        validate_relative(&self.export.config)?;
        let config = self.root.join(&self.export.config);
        if !config.is_file() {
            return err_loc!("Missing CMake package config '{}'", config.display());
        }
        Ok(self
            .root
            .join(self.export.config.parent().unwrap_or(Path::new(""))))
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
    fn local_configs_must_exist_under_the_install_root() -> anyhow::Result<()> {
        let root =
            create_install_tree(&[("FooConfig.cmake", ""), ("lib/cmake/BarConfig.cmake", "")])?;
        let binding = |config: &str| PackageBinding {
            root: root.clone(),
            export: PackageExport {
                name: "Foo".into(),
                config: config.into(),
            },
        };
        assert_eq!(binding("FooConfig.cmake").config_directory()?, root);
        assert_eq!(
            binding("lib/cmake/BarConfig.cmake").config_directory()?,
            root.join("lib/cmake")
        );
        assert!(binding("MissingConfig.cmake").config_directory().is_err());
        assert!(binding("../FooConfig.cmake").config_directory().is_err());
        fs::remove_dir_all(root)?;
        Ok(())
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
