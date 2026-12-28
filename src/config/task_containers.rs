use super::FileConfig;
use crate::cmake_build_install::{BuildInstallInput, BuildInstallOutput, BuildInstallTask};
use crate::cmake_configure::{
    CMakeConfigureInfo, CMakeConfigureInput, CMakeConfigureOutput, CMakeConfigureTask,
};
use crate::compile_commands::{CompileCommandsInput, CompileCommandsTask};
use crate::conan_executor::{ConanInstallInput, ConanInstallOutput, ConanInstallTask};
use crate::cmake_packages::PackageRoot;
use crate::cmake_configure::CMakePackageConfig;
use crate::task::{
    DataContainer, DataContainerBase, FingerprintProvider, IncrementalDataContainer,
};
use diag_trace::{anyhow_loc, err_loc};
use petgraph::visit::Dfs;
use std::collections::{BTreeMap, HashSet};

impl FileConfig {
    // Task inputs own configuration composition; executors only receive resolved arguments.
    fn get_cmake_executor_info(&self, name: &str) -> anyhow::Result<CMakeConfigureInfo> {
        let cache = self.get_interrupt_repo_cache(name)?;

        let repo_dir = &cache.borrow().repo_dir;

        let repo_config = self.get_repo_config(name)?;

        let cache_borrow = cache.borrow();
        let need_cmake_fresh = cache_borrow.need_cmake_fresh;

        let conan_toolchain_path = if repo_config.conan_toolchain_managed_by_cmake {
            None
        } else {
            let path = cache_borrow.get_abs_path(&cache_borrow.conan_toolchain_path);
            if !path.is_file() {
                return err_loc!("No generated Conan toolchain for '{}'. Run repo_debug with --conan", name);
            }
            Some(path)
        };

        let mut extra_cmake_configure_options = self.common_cmake_configure_options.clone();
        extra_cmake_configure_options.extend(repo_config.extra_cmake_configure_options.clone());

        Ok(CMakeConfigureInfo {
            sccache: self.sccache.unwrap_or(true) && crate::msbuild_sccache::executable().is_some(),
            repo_path: repo_dir.clone(),
            build_config: self.config.clone(),
            need_cmake: cache_borrow.need_cmake || need_cmake_fresh,
            need_cmake_fresh,
            conan_toolchain_path,
            conan_toolchain_hash: cache_borrow.conan_toolchain_hash,
            extra_options: extra_cmake_configure_options,
            cmake_generator_keyword: repo_config.cmake_generator_keyword.clone(),
        })
    }
}

impl DataContainerBase for FileConfig {
    fn save(&self) -> anyhow::Result<()> {
        self.save_interrupt_cache()
    }

    fn mark_task_finish(&mut self, repo_name: &str, task_id: &str) -> anyhow::Result<()> {
        self.interrupt_cache
            .completed_tasks
            .entry(task_id.to_string())
            .or_insert(HashSet::new())
            .insert(repo_name.to_string());
        Ok(())
    }

    fn is_task_finished(&self, repo_name: &str, task_id: &str) -> anyhow::Result<bool> {
        Ok(self
            .interrupt_cache
            .completed_tasks
            .get(task_id)
            .is_some_and(|repo_names| repo_names.contains(repo_name)))
    }
}

impl FingerprintProvider for FileConfig {
    fn get_fingerprint_json(
        &self,
        repo_name: &str,
        task_id: &str,
    ) -> anyhow::Result<serde_json::Value> {
        Ok(self
            .interrupt_cache
            .interrupt_repo_cache
            .get(repo_name)
            .map_or(serde_json::Value::Null, |repo_cache| {
                repo_cache
                    .borrow()
                    .task_fingerprints
                    .get(task_id)
                    .cloned()
                    .unwrap_or(serde_json::Value::Null)
            }))
    }

    fn save_fingerprint_json(
        &mut self,
        repo_name: &str,
        task_id: &str,
        fingerprint: serde_json::Value,
    ) -> anyhow::Result<()> {
        self.interrupt_cache
            .interrupt_repo_cache
            .get(repo_name)
            .ok_or_else(|| anyhow_loc!("Repo cache not found for: {}", repo_name))?
            .borrow_mut()
            .task_fingerprints
            .insert(task_id.to_string(), fingerprint);
        Ok(())
    }
}

impl DataContainer<ConanInstallTask> for FileConfig {
    fn get_input(&self, name: &str, _task_id: &str) -> anyhow::Result<ConanInstallInput> {
        let cache = self.get_interrupt_repo_cache(name)?.borrow();
        let repo_config = self.get_repo_config(name)?;
        let mut extra_options = self.common_conan_install_options.clone();
        extra_options.extend(repo_config.extra_conan_install_options.clone());
        let cached = cache.conan_packages.as_ref().is_some_and(|packages| {
            packages.iter().all(|package| {
                package
                    .exports
                    .iter()
                    .all(|export| package.root.join(&export.config).is_file())
            })
        });
        Ok(ConanInstallInput {
            repo_dir: cache.repo_dir.clone(),
            extra_options,
            need_update: self.need_conan_install_update,
            // 旧缓存即使保留了全部包，也要由本工具重新安装一次，取得可信的安装哈希。
            need_install: self.need_conan_install || cache.conan_toolchain_hash.is_none() || !cached,
        })
    }

    fn save_output(
        &mut self,
        repo_name: &str,
        _task_id: &str,
        output: Option<ConanInstallOutput>,
    ) -> anyhow::Result<()> {
        if let Some(install) = output {
            let mut cache = self.get_interrupt_repo_cache(repo_name)?.borrow_mut();
            cache.conan_toolchain_path = install
                .toolchain_path
                .map(|path| cache.get_rel_path(&path))
                .transpose()?
                .unwrap_or_default();
            cache.conan_toolchain_hash = Some(install.toolchain_hash);
            cache.conan_packages = Some(install.packages);
        }
        Ok(())
    }
}

fn local_package_dirs(roots: Vec<PackageRoot>) -> anyhow::Result<Vec<CMakePackageConfig>> {
    let mut dirs = BTreeMap::new();
    for package in roots {
        for export in package.exports {
            let directory = export.config_directory(&package.root)?;
            if let Some(first) = dirs.insert(export.name.clone(), directory.clone()) {
                if first != directory {
                    return err_loc!("Local CMake package '{}' has conflicting directories '{}' and '{}'",
                        export.name, first.display(), directory.display());
                }
            }
        }
    }
    Ok(dirs.into_iter().map(|(name, directory)| CMakePackageConfig { name, directory }).collect())
}

impl FileConfig {
    // 配置和缓存归一化必须覆盖同一批本地安装目录，包括传递依赖。
    fn local_dependency_packages(&self, name: &str) -> anyhow::Result<Vec<PackageRoot>> {
        // 从 graph 获得当前节点的所有依赖项
        let graph = &self.dependency_topological_info.graph;
        let start_node = graph
            .node_indices()
            .find(|&idx| graph.node_weight(idx).map(|s| s.as_str()) == Some(name))
            .ok_or_else(|| anyhow_loc!("Package {} not found in dependency graph", name))?;

        let mut all_deps = HashSet::new();

        // 使用深度优先搜索遍历依赖项
        let mut dfs = Dfs::new(&graph, start_node);
        while let Some(nx) = dfs.next(&graph) {
            if nx != start_node {
                // 跳过起始节点本身
                all_deps.insert(nx);
            }
        }

        let mut all_dep_info = Vec::new();
        for dep in all_deps {
            let dep_name = graph
                .node_weight(dep)
                .ok_or_else(|| anyhow_loc!("Node weight not found for node {:?}", dep))?;
            // 跳过 enable=false 的依赖，不为其构造 CMake 依赖信息
            if !self.is_dependency_enabled_in_config(dep_name) {
                continue;
            }
            let cache = self.get_interrupt_repo_cache(dep_name)?.borrow();
            all_dep_info.extend(cache.cmake_packages.iter().cloned());
        }

        Ok(all_dep_info)
    }
}

impl IncrementalDataContainer<CMakeConfigureTask> for FileConfig {
    fn get_input(&self, repo_name: &str) -> anyhow::Result<CMakeConfigureInput> {
        let name = repo_name;
        let local_package_dirs = local_package_dirs(self.local_dependency_packages(name)?)?;
        let cache = self.get_interrupt_repo_cache(name)?.borrow();
        // 保留 Conan 图顺序，由配置任务决定使用哪个同名导出。
        let mut conan_package_dirs = BTreeMap::new();
        for package in cache.conan_packages.iter().flatten() {
            for export in &package.exports {
                conan_package_dirs.entry(export.name.clone()).or_insert_with(Vec::new)
                    .push(export.config_directory(&package.root)?);
            }
        }
        let cmake_executor_info = self.get_cmake_executor_info(name)?;
        Ok(CMakeConfigureInput {
            repo_config: cmake_executor_info,
            local_package_dirs,
            conan_package_dirs,
        })
    }
    fn save_output(&mut self, repo_name: &str, output: CMakeConfigureOutput) -> anyhow::Result<()> {
        self.set_cmake_executor_output(repo_name, output)?;
        Ok(())
    }
}

impl DataContainer<BuildInstallTask> for FileConfig {
    fn get_input(&self, name: &str, _task_id: &str) -> anyhow::Result<BuildInstallInput> {
        let cache = self.get_interrupt_repo_cache(name)?;
        let repo_cache = cache.borrow();

        // VS reads the switch at build time, even when configure was skipped.
        let use_sccache = if repo_cache.cmake_generator.contains("Visual Studio") {
            self.sccache.unwrap_or(true) && crate::msbuild_sccache::executable().is_some()
        } else {
            repo_cache.use_sccache
        };
        Ok(BuildInstallInput {
            sccache_packages: if use_sccache {
                let mut roots: Vec<_> = self.local_dependency_packages(name)?
                    .into_iter().map(|pkg| pkg.root).collect();
                roots.sort();
                roots.dedup();
                roots.extend(repo_cache.conan_packages.iter().flatten().map(|pkg| pkg.root.clone()));
                Some(roots)
            } else {
                None
            },
            repo_path: repo_cache.repo_dir.clone(),
            build_config: self.config.clone(),
            need_install: name != self.executable.identification_name, // 可执行程序不安装，只构建
            install_prefix: repo_cache.get_abs_path(&repo_cache.install_prefix),
            cmake_binary_dir: repo_cache.get_abs_path(&repo_cache.cmake_binary_dir),
            extra_options: {
                let mut options = self.common_cmake_build_options.clone();
                options.extend(
                    self.get_repo_config(name)?
                        .extra_cmake_build_options
                        .clone(),
                );
                options
            },
            cmake_generator: repo_cache.cmake_generator.clone(),
        })
    }
    fn save_output(
        &mut self,
        name: &str,
        _task_id: &str,
        output: Option<BuildInstallOutput>,
    ) -> anyhow::Result<()> {
        let cache = self.get_interrupt_repo_cache(name)?;

        let packages = output
            .into_iter()
            .map(|install| PackageRoot {
                name: name.to_owned(),
                root: install.install_prefix,
                exports: install.exports,
            })
            .collect();
        cache.borrow_mut().cmake_packages = packages;
        Ok(())
    }
}

impl IncrementalDataContainer<CompileCommandsTask> for FileConfig {
    fn get_input<'a>(&'a self, name: &str) -> anyhow::Result<CompileCommandsInput<'a>> {
        let sln_path = if self.is_visual_studio_generator(name)? {
            let sln_path = self.get_sln_file_path(name)?;
            if !sln_path.exists() {
                return err_loc!(
                    "Solution file not found for compile commands generation: {}",
                    sln_path.display()
                );
            }
            Some(sln_path)
        } else {
            None
        };
        Ok(CompileCommandsInput {
            compile_commands_config: &self.compile_commands_config,
            sln_path,
        })
    }
    fn save_output(&mut self, _repo_name: &str, _output: ()) -> anyhow::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::InterruptRepoCache;
    use crate::repo_config::RepoConfig;
    use std::cell::RefCell;
    use std::path::PathBuf;

    #[test]
    fn only_unambiguous_local_exports_are_bound() -> anyhow::Result<()> {
        use crate::cmake_packages::PackageExport;

        let package = |name: &str, root: &str, exports: &[&str]| PackageRoot {
            name: name.into(),
            root: root.into(),
            exports: exports
                .iter()
                .map(|name| PackageExport {
                    name: (*name).into(),
                    config: format!("cmake/{name}Config.cmake").into(),
                })
                .collect(),
        };
        let temp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let foo_root = temp.join("foo");
        let bar_root = temp.join("bar");
        for root in [&foo_root, &bar_root] {
            std::fs::create_dir_all(root.join("cmake"))?;
            for name in ["Alpha", "Beta"] {
                std::fs::write(root.join(format!("cmake/{name}Config.cmake")), "")?;
            }
        }
        let foo = package("Foo", foo_root.to_str().unwrap(), &["Alpha", "Beta"]);
        let selected = local_package_dirs(vec![foo.clone(), foo.clone()])?;
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].name, "Alpha");
        assert_eq!(selected[1].name, "Beta");
        let bar = package("Bar", bar_root.to_str().unwrap(), &["Alpha"]);
        assert!(local_package_dirs(vec![foo, bar]).is_err());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn skipped_install_preserves_hash_regardless_of_injection() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("repo-debug-toolchain-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir)?;
        let path = dir.join("conan_toolchain.cmake");
        std::fs::write(&path, "original")?;
        let mut config = FileConfig {
            executable: RepoConfig {
                identification_name: "app".into(),
                ..RepoConfig::empty()
            },
            ..FileConfig::default()
        };
        config.interrupt_cache.interrupt_repo_cache.insert(
            "app".into(),
            RefCell::new(InterruptRepoCache {
                repo_dir: dir.clone(),
                ..InterruptRepoCache::default()
            }),
        );
        let save = <FileConfig as DataContainer<ConanInstallTask>>::save_output;
        let output = |hash| Some(ConanInstallOutput {
            toolchain_path: Some(path.clone()),
            toolchain_hash: hash,
            packages: Vec::new(),
        });
        // 模拟只有有效包列表、没有安装哈希的旧缓存，不能依赖包列表缺失来触发安装。
        config.get_interrupt_repo_cache("app")?.borrow_mut().conan_packages = Some(Vec::new());
        for managed in [false, true] {
            config.executable.conan_toolchain_managed_by_cmake = managed;
            let input = <FileConfig as DataContainer<ConanInstallTask>>::get_input(
                &config, "app", "conan_install",
            )?;
            assert!(input.need_install);
            assert!(!input.need_update);
        }
        save(&mut config, "app", "conan_install", output(1))?;
        std::fs::write(&path, "external")?;
        for managed in [false, true] {
            config.executable.conan_toolchain_managed_by_cmake = managed;
            let input = <FileConfig as DataContainer<ConanInstallTask>>::get_input(
                &config, "app", "conan_install",
            )?;
            assert!(!input.need_install);
            save(&mut config, "app", "conan_install", None)?;
            let info = config.get_cmake_executor_info("app")?;
            assert_eq!(info.conan_toolchain_hash, Some(1));
            assert_eq!(info.conan_toolchain_path.is_some(), !managed);
        }
        save(&mut config, "app", "conan_install", output(2))?;
        assert_eq!(config.get_cmake_executor_info("app")?.conan_toolchain_hash, Some(2));
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn sccache_includes_enabled_local_dependencies_and_conan() -> anyhow::Result<()> {
        let mut config = FileConfig::default();
        config.executable.identification_name = "app".into();
        config.possible_dependencies.push(RepoConfig {
            identification_name: "disabled".into(),
            enable: false,
            ..RepoConfig::empty()
        });
        let graph = &mut config.dependency_topological_info.graph;
        let app = graph.add_node("app".into());
        let direct = graph.add_node("direct".into());
        let indirect = graph.add_node("indirect".into());
        let disabled = graph.add_node("disabled".into());
        graph.add_edge(app, direct, Default::default());
        graph.add_edge(direct, indirect, Default::default());
        graph.add_edge(app, disabled, Default::default());
        let package = |name: &str| PackageRoot {
            name: name.into(),
            root: PathBuf::from(name).join("install"),
            exports: Vec::new(),
        };
        for name in ["app", "direct", "indirect"] {
            config.interrupt_cache.interrupt_repo_cache.insert(name.into(), RefCell::new(InterruptRepoCache {
                use_sccache: true,
                cmake_packages: vec![package(name)],
                conan_packages: Some(vec![package("conan")]),
                ..InterruptRepoCache::default()
            }));
        }
        let input = <FileConfig as DataContainer<BuildInstallTask>>::get_input(&config, "app", "build_install")?;
        assert_eq!(input.sccache_packages.unwrap(), ["direct", "indirect", "conan"].map(|name| package(name).root));
        Ok(())
    }

    #[test]
    fn action_inputs_merge_common_before_repository_options() {
        let mut file_config = FileConfig {
            common_cmake_build_options: vec!["--parallel".into(), "4".into()],
            common_conan_install_options: vec!["--build=missing".into()],
            common_cmake_configure_options: vec!["-DCOMMON=ON".into()],
            executable: RepoConfig {
                identification_name: "app".to_string(),
                extra_cmake_build_options: vec!["--verbose".into()],
                extra_conan_install_options: vec![
                    "--output-folder".into(),
                    "path with spaces".into(),
                ],
                extra_cmake_configure_options: vec!["-DLOCAL=ON".into()],
                ..RepoConfig::empty()
            },
            ..FileConfig::default()
        };
        let mut repo_cache = InterruptRepoCache::default();
        repo_cache.repo_dir = PathBuf::from("D:\\repo");
        repo_cache.cmake_project_name = "pkg".to_string();
        repo_cache.install_prefix = PathBuf::from("install");
        repo_cache.cmake_binary_dir = PathBuf::from("build");
        file_config
            .interrupt_cache
            .interrupt_repo_cache
            .insert("app".to_string(), RefCell::new(repo_cache));

        let input = <FileConfig as DataContainer<BuildInstallTask>>::get_input(
            &file_config,
            "app",
            "build_install",
        )
        .expect("build install input should be created");

        assert_eq!(input.extra_options, ["--parallel", "4", "--verbose"]);
        let conan = <FileConfig as DataContainer<ConanInstallTask>>::get_input(
            &file_config,
            "app",
            "conan_install",
        )
        .unwrap();
        assert_eq!(
            conan.extra_options,
            ["--build=missing", "--output-folder", "path with spaces"]
        );
        let configure = file_config.get_cmake_executor_info("app").unwrap();
        assert_eq!(configure.extra_options, ["-DCOMMON=ON", "-DLOCAL=ON"]);
    }

    #[test]
    fn compile_commands_input_omits_solution_for_non_visual_studio_repo() {
        let mut file_config = FileConfig::default();
        let mut repo_cache = InterruptRepoCache::default();
        repo_cache.cmake_generator = "Ninja".to_string();
        file_config
            .interrupt_cache
            .interrupt_repo_cache
            .insert("pkg".to_string(), RefCell::new(repo_cache));

        let input = <FileConfig as IncrementalDataContainer<CompileCommandsTask>>::get_input(
            &file_config,
            "pkg",
        )
        .unwrap();

        assert!(input.sln_path.is_none());
    }
}
