# repo_debug

面向 **Windows + CMake Presets + Conan** 的多仓库本地联调工具。

当前实现重点：
- 读取配置并自动准备仓库
- 根据 Conan 依赖关系做拓扑排序并按顺序执行任务
- 支持中断恢复（`--continue`）
- 复用上次的 Conan 包结果，按需运行 CMake 配置和编译数据库生成
- 构建遇到 LNK/OBJ 相关错误时，自动执行针对性重试修复（仅影响出错项目）
- 支持合并多个仓库的 `.sln`，便于单窗口调试
- 支持 `each` 子命令对所有参与仓库批量执行同一命令

## 安装和更新

由于需要访问GitHub，初始化scoop和后续安装升级repo_debug都需要正确配置VPN代理，否则都有可能失败。

### 安装 Scoop 并添加本仓库 Bucket

这是**一次性**初始化安装器，只需在普通用户 PowerShell 中执行一次：

```powershell
irm 'https://raw.githubusercontent.com/fake-monkey/multi_repo_debug_tool/master/scripts/init_scoop.ps1' | iex
```

脚本会按需安装 Scoop、刷新当前终端的 `PATH`，并添加或验证本仓库的 `repo_debug` bucket。

### 安装和更新 repo_debug

首次发布为 alpha 通道。安装并检查版本：

```powershell
scoop install repo_debug/repo_debug-alpha
repo_debug --version
```

后续更新 alpha：

```powershell
scoop update repo_debug-alpha
repo_debug --version
```

未来 stable 通道发布后，使用 `repo_debug/repo_debug` 安装；stable 和 alpha 都暴露同一个 `repo_debug` 命令。两条通道均已安装时，可执行 `scoop reset repo_debug` 或 `scoop reset repo_debug-alpha` 切换当前生效通道。

Scoop 默认保留升级前的版本。需要回退时先用 `scoop info repo_debug-alpha` 查看本机版本，再执行 `scoop reset repo_debug-alpha@<version>`。不要在仍需回退时执行 cleanup。

## 1. 使用前自检

- 执行环境为 Windows（当前实现基于 Windows/VS 工具链假设）。
- 构建体系为 CMake Presets + Conan（不适用于非 CMake/Conan 体系）。
- 已安装 `git`、`conan`、`cmake`、Visual Studio / MSBuild。
- 如需生成 `compile_commands.json`，需额外安装 Clang Power Tools 扩展。

不支持场景（简版）：
- Conan 驱动 CMake 配置的流程（例如通过 Conan 直接发起/主导 configure）当前不支持。
- 判断标准：如果你的主流程是“先 Conan，再由 Conan 触发或控制 CMake configure”，而不是直接由 CMake 调用 Conan，则不在支持范围内。

## 2. 首次使用

建议按下面四步完成初始化：

1. 准备配置文件  
直接运行一次 `repo_debug`，工具会在当前目录尝试生成 `multi_repo_debug_param.json` 模板；按实际仓库信息补全后再继续。配置字段说明见下文 [4. 配置文件](#4-配置文件)。

2. 准备仓库并配置调试参数  
使用 `config` 子命令维护调试仓库列表与构建类型，例如：
```bash
repo_debug -c .\multi_repo_debug_param.json config --add D:\projects\lib_a D:\projects\lib_b --build-type RelWithDebInfo
```
如需移除仓库可使用 `config --remove`。

3. 检查分支状态  
先检查当前参与仓库是否位于预期分支：
```bash
repo_debug -c .\multi_repo_debug_param.json --check
```
若发现分支不符合预期，请先在对应仓库切换到正确分支，再继续后续步骤。  
可使用 `repo_debug each --switch-remote origin/<branch>` 快速批量切换到目标分支。

4. 执行首次完整刷新  
首次建议执行一次全量刷新，确保 Conan 依赖与 CMake 配置都处于最新状态：
```bash
repo_debug -c .\multi_repo_debug_param.json --cmake-fresh --conan-update
```

## 3. 常见使用场景

### 3.1 日常调试前编译

日常联调默认复用已有依赖，详见[外部依赖的更新原则](./docs/设计文档.md#外部依赖的更新时机由开发者决定)。首次运行、历史指纹缺失或无法解析、预设或配置参数变化、本地联调包增减、构建缓存缺失时，工具会自动执行普通 CMake 配置。切换生成器或 repo_debug 执行 Conan install 后发现 toolchain 内容变化时，工具会自动执行 `cmake --fresh`。

```bash
repo_debug -c .\multi_repo_debug_param.json
```

### 3.2 某仓库文件结构变化后重跑 CMake

当某个仓库增加、删除或重命名了源码/头文件时，可只对该仓库重跑 CMake：

```bash
repo_debug -c .\multi_repo_debug_param.json --cmake <repo_path>
```

### 3.3 批量切换到远端目标分支后构建

先按拓扑顺序批量切换分支，再执行主流程构建：

```bash
repo_debug -c .\multi_repo_debug_param.json each --switch-remote origin/main
repo_debug -c .\multi_repo_debug_param.json --conan-update
```

### 3.4 调整调试仓库和构建类型

先更新配置，再执行主流程：

```bash
repo_debug -c .\multi_repo_debug_param.json config --build-type Debug --add lib_b_path --remove lib_a_path
repo_debug -c .\multi_repo_debug_param.json
```

### 3.5 从中断点继续执行

建议按上键恢复上一次命令，并在末尾追加 `--continue`：

```bash
repo_debug -c .\multi_repo_debug_param.json <上一次的命令> --continue
```

## 4. 配置文件

默认配置文件名：`multi_repo_debug_param.json`（当前工作目录下）。

也可显式指定：

```bash
repo_debug -c path\to\multi_repo_debug_param.json
```

### 4.1 顶层字段

- `executable`: 主程序仓库（必填）
- `possible_dependencies`: 可能依赖仓库列表
- `debug_repo_names`: 需要重点调试的仓库标识名列表
- `config`: 构建类型（`Debug` / `Release` / `RelWithDebInfo` / `MinSizeRel`）
- `common_conan_install_options`: 全仓共用 Conan install 参数
- `common_cmake_configure_options`: 全仓共用 CMake configure 参数
- `sccache`：Ninja 和 Ninja Multi-Config 默认在 PATH 中找到 sccache.exe 时自动启用 C++ 编译缓存。设为 `false` 可关闭，设为 `true` 或省略字段恢复自动检测。repo_debug 在配置时统一设置或清除 CMAKE_CXX_COMPILER_LAUNCHER。
- `common_cmake_build_options`: 全仓共用 CMake build 参数
- `compile_commands_config`: `compile_commands.json` 相关配置

### 4.2 仓库字段（`executable` 与 `possible_dependencies[*]` 共用）

- `url`: 仓库地址（必填）
- `path`: 相对配置文件目录的本地路径（可选；不存在时会尝试按 `url` clone）
- `extra_conan_install_options`: 该仓库额外 Conan 参数
- `extra_cmake_configure_options`: 该仓库额外 CMake configure 参数
- `extra_cmake_build_options`: 该仓库额外 CMake build 参数
- `cmake_generator_keyword`: CMake 生成器的匹配关键字（默认 `"Visual Studio"`）。工具会在仓库的 `CMakeUserPresets.json` / `CMakePresets.json` 中查找 `generator` 字段包含该关键字的预设，并将其作为构建生成器。例如设置 `"Ninja"` 则匹配 `"Ninja"` 或 `"Ninja Multi-Config"` 等预设。
- `conan_toolchain_managed_by_cmake`: `true` 时不注入 `CMAKE_TOOLCHAIN_FILE`（兼容旧字段名 `use_cmake_conan_files`）。此设置只控制路径注入。项目或用户自行执行 Conan install 不会直接触发下次 Fresh。需要注入的文件缺失时，用 `--conan` 重新生成。
- `enable`: 是否参与构建分析（默认 `true`）

三组参数分别传给 Conan install、CMake configure 和 CMake build，均为字符串数组，省略时为空。各动作按公共参数、仓库附加参数的顺序逐项传递；重复选项按原生命令规则处理。相对路径以正在执行的仓库目录为基准。CMake install 暂不提供附加参数配置。

### 4.3 `compile_commands_config`

- `enabled`: 是否启用生成 `compile_commands.json`
- `options`: 传给 `clang-build.ps1` 的额外参数

### 4.4 最小示例

```json
{
  "executable": {
    "url": "https://github.com/example/app.git",
    "path": "app",
    "extra_conan_install_options": [],
    "extra_cmake_configure_options": [],
    "extra_cmake_build_options": [],
    "conan_toolchain_managed_by_cmake": false,
    "enable": true
  },
  "possible_dependencies": [
    {
      "url": "https://github.com/example/lib_a.git",
      "path": "lib_a",
      "extra_conan_install_options": [],
      "extra_cmake_configure_options": [],
      "extra_cmake_build_options": [],
      "conan_toolchain_managed_by_cmake": false,
      "enable": true
    }
  ],
  "debug_repo_names": ["lib_a"],
  "config": "RelWithDebInfo",
  "common_conan_install_options": ["--build=missing", "--output-folder", "build/conan"],
  "common_cmake_configure_options": [],
  "common_cmake_build_options": ["--parallel", "4"],
  "compile_commands_config": {
    "enabled": false,
    "options": []
  }
}
```

## 5. 命令总览

### 5.1 主流程（无子命令）

```bash
repo_debug [OPTIONS]
```

常用参数：
- `-c, --config-file <PATH>`: 指定配置文件
- `--check`: 只打印参与仓库分支信息后退出
- `--conan`: 强制执行 Conan install。中断缓存缺少 toolchain 哈希时，工具会自动为对应仓库执行一次普通安装，无需手动指定该选项。
- `--conan-update`: Conan install 且强制带 `--update`
- `--cmake [PATH ...]`: 强制对全部或指定仓库执行 CMake configure
- `--cmake-fresh [PATH ...]`: 强制对全部或指定仓库执行 CMake configure --fresh
- `--continue`: 从上次中断进度继续
- `--verbose`: 打开 debug 日志

### 5.2 `config` 子命令（低频配置维护）

```bash
repo_debug config --add <PATH...>
repo_debug config --remove <PATH...>
repo_debug config --build-type <TYPE>
```

规则：
- `--add/--remove` 可同用
- `--build-type` 可与 `--add/--remove` 同时使用
- `PATH` 需要能映射到已管理仓库路径

### 5.3 `each` 子命令（批量执行）

`each` 由三个可组合维度组成：执行动作、分支同步、仓库范围过滤。

#### 5.3.1 执行动作（运行外部命令）

```bash
repo_debug each -- git status -sb
```

说明：
- 在每个仓库根目录执行同一条外部命令
- 当命令参数中包含 `-` 开头内容时，建议使用 `--` 分隔

#### 5.3.2 分支同步动作（`--switch-remote`）

```bash
repo_debug each --switch-remote origin/main
```

说明：
- `--switch-remote <remote/branch>` 会在每个仓库执行 fetch/switch/pull（按当前分支状态选择具体 git 动作）
- 可与“执行动作”组合：先同步分支，再执行外部命令

#### 5.3.3 仓库范围过滤（`--only` / `--except`）

```bash
repo_debug each --only D:\repo\a D:\repo\b -- git status -sb
repo_debug each --except D:\repo\legacy --switch-remote origin/main
```

说明：
- `--only <PATH...>`：仅处理这些路径对应仓库（白名单）
- `--except <PATH...>`：跳过这些路径对应仓库（黑名单）
- `--only` 与 `--except` 互斥
- `PATH` 需要能映射到已管理仓库路径

通用行为：
- 按和主流程一致的依赖拓扑顺序遍历仓库
- `each` 不会执行 Conan/CMake/build/sln merge
- 失败时会提示是否继续处理后续仓库，并汇总 deferred errors
