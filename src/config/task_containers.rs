use super::FileConfig;
use crate::cmake_build_install::{BuildInstallInput, BuildInstallOutput, BuildInstallTask};
use crate::cmake_configure::{
    CMakeConfigureInfo, CMakeConfigureInput, CMakeConfigureOutput, CMakeConfigureTask,
};
use crate::compile_commands::{CompileCommandsInput, CompileCommandsTask};
use crate::conan_executor::{ConanInstallInput, ConanInstallOutput, ConanInstallTask};
use crate::stable_packages::{PackageBinding, PackageRoot};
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
                return err_loc!("No generated Conan toolchain for '{}'", name);
            }
            Some(path)
        };

        let mut extra_cmake_configure_options = self.common_cmake_configure_options.clone();
        extra_cmake_configure_options.extend(repo_config.extra_cmake_configure_options.clone());

        Ok(CMakeConfigureInfo {
            repo_path: repo_dir.clone(),
            build_config: self.config.clone(),
            need_cmake: cache_borrow.need_cmake || need_cmake_fresh,
            need_cmake_fresh,
            conan_toolchain_path,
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
        let cached = cache
            .conan_packages
            .get(&self.config)
            .is_some_and(|packages| {
                packages.iter().all(|package| {
                    package
                        .exports
                        .iter()
                        .all(|export| package.root.join(&export.config).is_file())
                })
            });
        // 只在本工具负责注入 toolchain 时，才需要保证上次记录的文件仍然存在；
        // 托管给项目时该文件不由本工具维护，无从校验，也就不作为重装依据。
        let toolchain_missing = !repo_config.conan_toolchain_managed_by_cmake
            && !cache.get_abs_path(&cache.conan_toolchain_path).is_file();
        Ok(ConanInstallInput {
            repo_dir: cache.repo_dir.clone(),
            extra_options,
            need_update: self.need_conan_install_update,
            need_install: self.need_conan_install || !cached || toolchain_missing,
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
            if let Some(path) = install.toolchain_path {
                cache.conan_toolchain_path = cache.get_rel_path(&path)?;
            }
            cache
                .conan_packages
                .insert(self.config.clone(), install.packages);
        }
        Ok(())
    }
}

fn select_package_bindings(
    roots: Vec<PackageRoot>,
    conan_packages: &[PackageRoot],
) -> anyhow::Result<Vec<PackageBinding>> {
    let mut local_names = HashSet::new();
    let mut bindings: BTreeMap<String, PackageBinding> = BTreeMap::new();
    for package in roots {
        local_names.insert(package.name.to_ascii_lowercase());
        let package_name = conan_packages
            .iter()
            .find(|conan| conan.name.eq_ignore_ascii_case(&package.name))
            .map_or(&package.name, |conan| &conan.name);
        for export in package.exports {
            let binding = PackageBinding {
                package_name: package_name.clone(),
                root: package.root.clone(),
                export,
            };
            let name = binding.export.name.clone();
            match bindings.entry(name) {
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(binding);
                }
                std::collections::btree_map::Entry::Occupied(entry) if entry.get() == &binding => {}
                std::collections::btree_map::Entry::Occupied(entry)
                    if entry.get().root == binding.root
                        && entry.get().export.config.parent() == binding.export.config.parent() => {
                }
                std::collections::btree_map::Entry::Occupied(entry) => {
                    let first = entry.get();
                    return err_loc!(
                        "Local CMake package '{}' is exported by both '{}' and '{}'",
                        entry.key(),
                        first.root.join(&first.export.config).display(),
                        binding.root.join(&binding.export.config).display()
                    );
                }
            }
        }
    }
    // Source selection is per Conan package. Never mix exports from two roots of the same package.
    // Across Conan packages, keep the first CMake export in graph order and Config path order.
    for package in conan_packages {
        if local_names.contains(&package.name.to_ascii_lowercase()) {
            continue;
        }
        for export in &package.exports {
            bindings
                .entry(export.name.clone())
                .or_insert_with(|| PackageBinding {
                    package_name: package.name.clone(),
                    root: package.root.clone(),
                    export: export.clone(),
                });
        }
    }
    Ok(bindings.into_values().collect())
}

impl DataContainer<CMakeConfigureTask> for FileConfig {
    fn get_input(&self, repo_name: &str, _task_id: &str) -> anyhow::Result<CMakeConfigureInput> {
        // 从 graph 获得当前节点的所有依赖项
        let graph = &self.dependency_topological_info.graph;
        let name = repo_name;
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
            if let Some(packages) = cache.cmake_packages.get(&self.config) {
                all_dep_info.extend(packages.iter().cloned());
            }
        }

        let cache = self.get_interrupt_repo_cache(name)?.borrow();
        let packages = cache.conan_packages.get(&self.config).ok_or_else(|| {
            anyhow_loc!("No Conan install result for '{}' ({})", name, self.config)
        })?;
        let dependencies = select_package_bindings(all_dep_info, packages)?;
        let cmake_executor_info = self.get_cmake_executor_info(name)?;
        Ok(CMakeConfigureInput {
            repo_config: cmake_executor_info,
            dependencies,
        })
    }
    fn save_output(
        &mut self,
        repo_name: &str,
        _task_id: &str,
        output: CMakeConfigureOutput,
    ) -> anyhow::Result<()> {
        self.set_cmake_executor_output(repo_name, output)?;
        Ok(())
    }
}

impl DataContainer<BuildInstallTask> for FileConfig {
    fn get_input(&self, name: &str, _task_id: &str) -> anyhow::Result<BuildInstallInput> {
        let cache = self.get_interrupt_repo_cache(name)?;
        let repo_cache = cache.borrow();

        Ok(BuildInstallInput {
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
        cache
            .borrow_mut()
            .cmake_packages
            .insert(self.config.clone(), packages);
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
    fn local_package_replaces_the_whole_conan_package() -> anyhow::Result<()> {
        use crate::stable_packages::PackageExport;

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
        let conan = [
            package("foo", "cache/foo", &["Alpha", "Beta"]),
            package("bar", "cache/bar", &["Bar"]),
        ];
        let selected =
            select_package_bindings(vec![package("Foo", "install/foo", &["Alpha"])], &conan)?;
        assert_eq!(selected.len(), 2);
        assert_eq!(selected[0].export.name, "Alpha");
        assert_eq!(selected[0].package_name, "foo");
        assert_eq!(selected[0].root, PathBuf::from("install/foo"));
        assert_eq!(selected[1].export.name, "Bar");

        let restored = select_package_bindings(Vec::new(), &conan)?;
        assert_eq!(restored[0].package_name, selected[0].package_name);
        assert_eq!(restored[0].export.config, selected[0].export.config);
        assert_eq!(restored[0].root, PathBuf::from("cache/foo"));
        assert!(restored.iter().any(|binding| binding.export.name == "Beta"));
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
