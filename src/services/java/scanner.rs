// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Java 本地扫描（B7）
//!
//! 对应源文件：Services/JavaProvider.cs（Qomicex.Core.AOT）
//!
//! 拆分说明：源 `internal sealed class JavaProvider` 一个类三个职责——
//! 本文件（scanner.rs）只做**本地扫描**（`JavaScanner`）；
//! recommend.rs（`JavaRecommender`）与 download.rs（`JavaDownloader`）由
//! 并行批次翻译，本文件不引用他们。
//!
//! 覆盖方法（源方法名 → 本文件）：
//! - `Search` → `search`；`SearchQuick` → `search_quick`；`SearchDeep` → `search_deep`
//! - `SearchCustom` → `search_custom`；`ProcessResults` → `process_results`
//! - `BreadthFirstSearch` → `breadth_first_search`；`ShouldExclude` → `should_exclude`
//! - `SearchMinecraftRuntime` → `search_minecraft_runtime`
//! - 环境变量 / 注册表 / 高优先级路径 / PATH 改由 `qomicex-platform` 的
//!   `JavaEnvironment::candidates()` 统一提供（来源标签见 `search_platform_candidates`）
//! - `AddJavaIfValid` / `GetJavaInfo` / `GetNormalizedMajorVersion` /
//!   `TryGetVersionFromCommand` / `GetJavaExecutablePath` / `GetValidDrives` → 同名 snake_case
//! - 常量：`ExcludedPaths` → `EXCLUDED_PATHS`
//!
//! 关键移植决策：
//! - 并发：`Parallel.ForEach(MaxDegreeOfParallelism = 4)` → `for_each_parallel`
//!   （std::thread::scope + 原子工作索引，恰好 4 worker）；`ConcurrentBag` →
//!   `Mutex<Vec<JavaResult>>`；`ConcurrentDictionary<string,bool>` → `Mutex<HashSet<String>>`
//! - `Path.GetFullPath` → util/platform.rs 的 `normalize_path`（词法折叠、分隔符统一 '/'）
//! - `Trace.WriteLine` → `eprintln!`（项目既有约定，见 util/file_helper.rs）
//! - 注册表 / 环境变量 / PATH 等系统级来源不做本地枚举，透传 `qomicex-platform`
//! - `search` 为同步实现（源 Task.FromResult 纯同步）；trait 的 async 包装由 facade 后置

use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use crate::error::Error;
use crate::models::download::DownloadMirror;
use crate::models::java::{JavaResult, JavaSearchMode, JavaSearchOptions, JavaState, JavaType};
use crate::util::platform::normalize_path;

/// 排除目录集合（源：`ExcludedPaths` 静态字段，`StringComparer.OrdinalIgnoreCase`）。
/// C# 集合大小写不敏感 → 存储时统一小写，比较侧也小写（`should_exclude` / `search_custom`）。
static EXCLUDED_PATHS: LazyLock<HashSet<String>> = LazyLock::new(|| {
    [
        "Windows",
        "ProgramData",
        "$Recycle.Bin",
        "System32",
        "SysWOW64",
        "WinSxS",
        "node_modules",
        ".git",
        ".svn",
        ".hg",
        "target",
        "build",
        "dist",
        ".gradle",
        ".m2",
        ".nuget",
        ".vscode",
        ".idea",
        "__pycache__",
        ".venv",
        "venv",
        "env",
        ".tox",
        ".pytest_cache",
        ".cargo",
        ".rustup",
        ".npm",
        ".yarn",
        ".pnpm-store",
        ".next",
        ".nuxt",
        "out",
        ".output",
        ".parcel-cache",
        ".webpack",
        ".cache",
        ".angular",
        ".svelte-kit",
        ".nyc_output",
        ".coverage",
        ".sonarqube",
        ".scannerwork",
        ".vs",
        ".vscode-test",
        "obj",
        "Steam",
        "Epic Games",
        "Origin",
        "EA Games",
        "Battle.net",
        "Ubisoft Game Launcher",
        "GOG Galaxy",
        "Temp",
        "tmp",
        "temp",
        "Downloads",
        "Prefetch",
        "Recent",
        "Cookies",
        "History",
        "INetCache",
        "Docker",
        "containerd",
        "JavaAppletPlugin.plugin",
    ]
    .into_iter()
    .map(str::to_lowercase)
    .collect()
});

/// Java 扫描器（源：`JavaProvider` 的扫描职责拆分）。
///
/// `#[allow(dead_code)]`：facade 组合（api/java.rs 的 JavaProvider trait 实现）
/// 尚未接线，构造与 search 暂未被调用（源 JavaProvider 被核心调用；接线后移除）。
///
/// 字段说明：`http_client` 对应源 `_http`、`mirror` 对应源构造参数 `DownloadMirror`——
/// 扫描逻辑本身均不使用（纯本地探测），保留二者以与 recommend.rs / download.rs
/// 保持同一构造契约（共享注入）。C# 提供版构造器为 `JavaProvider(HttpClient http)`，
/// 任务指令要求扫描器构造另含 DownloadMirror 参数，按任务实现。
#[allow(dead_code)]
pub(crate) struct JavaScanner {
    /// HTTP 客户端（源：`JavaProvider._http`；扫描不使用，供统一注入契约）
    #[allow(dead_code)]
    http_client: reqwest::Client,
    /// 镜像偏好（源：构造参数 DownloadMirror；扫描不使用，供下载源选用契约）
    #[allow(dead_code)]
    mirror: DownloadMirror,
}

#[allow(dead_code)]
impl JavaScanner {
    /// 构造扫描器（源：`JavaProvider(HttpClient http, DownloadMirror mirror)`）。
    pub(crate) fn new(http_client: reqwest::Client, preferred_mirror: DownloadMirror) -> Self {
        Self {
            http_client,
            mirror: preferred_mirror,
        }
    }

    /// 按搜索选项扫描本机 Java 环境（源：`Search`）。
    ///
    /// - `options == null`（ArgumentNullException）→ `&JavaSearchOptions` 不可空，无映射；
    /// - Custom 模式缺 CustomRootPath（ArgumentException）→ `Err(Error::Params)`（消息逐字）；
    /// - 未知模式（ArgumentOutOfRangeException）→ Rust 闭枚举不可达。
    ///
    /// 同步实现（源为 Task.FromResult 纯同步逻辑）；trait（api/java.rs）的
    /// async 包装由 facade 后置负责。
    pub(crate) fn search(&self, options: &JavaSearchOptions) -> Result<Vec<JavaResult>, Error> {
        if options.mode == JavaSearchMode::Custom
            && options
                .custom_root_path
                .as_deref()
                .is_none_or(str::is_empty)
        {
            return Err(Error::Params {
                message: "Custom模式必须提供CustomRootPath".to_string(),
                source: None,
            });
        }

        Ok(match options.mode {
            JavaSearchMode::Quick => self.search_quick(options),
            JavaSearchMode::Deep => self.search_deep(options),
            JavaSearchMode::Custom => self.search_custom(options),
        })
    }

    /// 快速搜索（源：`SearchQuick`）。
    ///
    /// 平台候选（环境变量 / 注册表 / 高优先级目录 / macOS java_home / PATH）由
    /// `qomicex-platform` 统一提供，之后补 Minecraft runtime（GameDir 非空时）。
    fn search_quick(&self, options: &JavaSearchOptions) -> Vec<JavaResult> {
        let results: Mutex<Vec<JavaResult>> = Mutex::new(Vec::new());
        let discovered_paths: Mutex<HashSet<String>> = Mutex::new(HashSet::new());

        search_platform_candidates(&results, &discovered_paths, options);

        if let Some(game_dir) = options.game_dir.as_deref() {
            if !game_dir.is_empty() {
                search_minecraft_runtime(game_dir, &results, &discovered_paths, options);
            }
        }

        process_results(&results.into_inner().unwrap(), options)
    }

    /// 深度搜索（源：`SearchDeep`）。
    ///
    /// 先跑快速搜索并把结果路径全部标记为已发现，再对有效驱动器根目录
    /// 并行（4 worker）做 BFS；每个驱动器的 BFS 内部已吞错，源外层
    /// `catch (Exception ex)` 的 Trace 在 Rust 无等价物（无异常传播），等义省略。
    fn search_deep(&self, options: &JavaSearchOptions) -> Vec<JavaResult> {
        let results: Mutex<Vec<JavaResult>> = Mutex::new(Vec::new());
        let discovered_paths: Mutex<HashSet<String>> = Mutex::new(HashSet::new());

        let quick_results = self.search_quick(options);
        for java in quick_results {
            discovered_paths
                .lock()
                .unwrap()
                .insert(normalize_path(&java.path));
            results.lock().unwrap().push(java);
        }

        // Android 全盘 BFS 只会得到成片的 EACCES，且 Java 由 Bundled 候选覆盖。
        let drives = if cfg!(target_os = "android") {
            Vec::new()
        } else {
            get_valid_drives(options.include_network_drives)
        };
        for_each_parallel(&drives, |drive| {
            breadth_first_search(drive, &results, &discovered_paths, options, &EXCLUDED_PATHS);
        });

        process_results(&results.into_inner().unwrap(), options)
    }

    /// 自定义路径搜索（源：`SearchCustom`）。
    ///
    /// 差异：源在 SearchCustom 开头重复校验 CustomRootPath（Search 已校验，
    /// 经 search() 进入时不可达）→ 等义省略；其余逐字保留：
    /// 根路径不存在 → 空列表；exclude = 内置 ExcludedPaths + CustomExcludePaths
    /// （OrdinalIgnoreCase → 小写）；单根 BFS（无并行）。
    fn search_custom(&self, options: &JavaSearchOptions) -> Vec<JavaResult> {
        let Some(root_path) = options.custom_root_path.as_deref() else {
            return Vec::new();
        };
        if !Path::new(root_path).is_dir() {
            return Vec::new();
        }

        let mut excludes: HashSet<String> = EXCLUDED_PATHS.clone();
        for path in &options.custom_exclude_paths {
            excludes.insert(path.to_lowercase());
        }

        let results: Mutex<Vec<JavaResult>> = Mutex::new(Vec::new());
        let discovered_paths: Mutex<HashSet<String>> = Mutex::new(HashSet::new());

        breadth_first_search(root_path, &results, &discovered_paths, options, &excludes);

        process_results(&results.into_inner().unwrap(), options)
    }
}

/// 结果整理（源：`ProcessResults`）：有效（State == Valid）在前，同状态按
/// MajorVersion 降序，取前 MaxResults 条。LINQ OrderBy/ThenBy 稳定排序 →
/// Rust `sort_by` 同为稳定排序，同序。`Take(count)` 对 count <= 0 返回空
/// （C# Enumerable.Take 语义）。
fn process_results(results: &[JavaResult], options: &JavaSearchOptions) -> Vec<JavaResult> {
    let mut sorted = results.to_vec();
    sorted.sort_by(|a, b| {
        (a.state != JavaState::Valid)
            .cmp(&(b.state != JavaState::Valid))
            .then(b.major_version.cmp(&a.major_version))
    });
    if options.max_results <= 0 {
        return Vec::new();
    }
    sorted.truncate(options.max_results as usize);
    sorted
}

/// 广度优先目录搜索（源：`BreadthFirstSearch`，特殊兼容，逐字保留）。
///
/// - 队列 (path, depth)，根 depth = 0；`while queue 非空 && results.len() < MaxResults`；
/// - `depth > MaxDepth` → 跳过该节点（根为 0，即最多下钻 MaxDepth 层）；
/// - 当前目录命中 java 可执行文件 → AddJavaIfValid(`BFS:{root}`) 后 **continue**
///   （不下钻子目录，与源一致）；
/// - 子目录过滤顺序：ShouldExclude → 隐藏目录（scan_hidden_folders=false 时跳过）→ 入队；
/// - 错误：目录读取失败 → eprintln（源 UnauthorizedAccessException 静默吞掉 +
///   其余异常 Trace.WriteLine；Rust 合并为日志后继续）。
fn breadth_first_search(
    root_path: &str,
    results: &Mutex<Vec<JavaResult>>,
    discovered_paths: &Mutex<HashSet<String>>,
    options: &JavaSearchOptions,
    excludes: &HashSet<String>,
) {
    let mut queue: VecDeque<(String, i32)> = VecDeque::new();
    queue.push_back((root_path.to_string(), 0));

    while !queue.is_empty() {
        if results.lock().unwrap().len() >= options.max_results as usize {
            break;
        }
        let Some((current_path, depth)) = queue.pop_front() else {
            break;
        };

        if depth > options.max_depth {
            continue;
        }

        if let Some(java_path) = get_java_executable_path(&current_path) {
            add_java_if_valid(
                &java_path,
                results,
                discovered_paths,
                options,
                &format!("BFS:{root_path}"),
            );
            continue;
        }

        let Ok(entries) = std::fs::read_dir(&current_path) else {
            eprintln!("BFS 扫描 {current_path} 失败: 读取目录失败");
            continue;
        };

        for entry in entries {
            let Ok(entry) = entry else {
                continue;
            };
            if !entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let sub_dir = entry.path();
            let dir_name = sub_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();

            if should_exclude(sub_dir.to_string_lossy().as_ref(), &dir_name, excludes) {
                continue;
            }

            if !options.scan_hidden_folders && is_hidden(&sub_dir) {
                continue;
            }

            queue.push_back((sub_dir.to_string_lossy().into_owned(), depth + 1));
        }
    }
}

/// 目录是否应排除（源：`ShouldExclude`，逐字保留 + Unix 虚拟目录增补）。
///
/// 1. 目录名在 exclude 集合中（大小写不敏感 → 统一小写）；
/// 2. **任一 exclude 子串出现在完整路径任意位置即排除**（源
///    `fullPath.IndexOf(exclude, OrdinalIgnoreCase) >= 0`；"build" 等短名
///    误伤路径的行为 bug-for-bug 保留）；
/// 3. Windows 下以 `\\`（UNC）开头 → 排除；
/// 4. 点目录排除，白名单 `.jdks/.sdkman/.jenv/.jabba/.asdf`；
/// 5. Unix 虚拟文件系统（/dev /proc /sys /run）→ 排除（平台适配增补：
///    无 Java 安装价值；/dev/fd 指回进程自身 fd，BFS 入队自引用）。
fn should_exclude(full_path: &str, dir_name: &str, excludes: &HashSet<String>) -> bool {
    if cfg!(unix) && is_unix_virtual_fs(full_path) {
        return true;
    }

    let dir_name_lower = dir_name.to_lowercase();
    if excludes.contains(&dir_name_lower) {
        return true;
    }

    let full_path_lower = full_path.to_lowercase();
    for exclude in excludes {
        if full_path_lower.contains(exclude.as_str()) {
            return true;
        }
    }

    if cfg!(windows) && full_path.starts_with("\\\\") {
        return true;
    }

    if dir_name.starts_with('.')
        && !dir_name.eq_ignore_ascii_case(".jdks")
        && !dir_name.eq_ignore_ascii_case(".sdkman")
        && !dir_name.eq_ignore_ascii_case(".jenv")
        && !dir_name.eq_ignore_ascii_case(".jabba")
        && !dir_name.eq_ignore_ascii_case(".asdf")
    {
        return true;
    }

    false
}

/// Unix 虚拟文件系统路径判定：精确前缀匹配（`/dev` 命中但 `/devtools` 不误伤）。
fn is_unix_virtual_fs(full_path: &str) -> bool {
    ["/dev", "/proc", "/sys", "/run"].iter().any(|prefix| {
        full_path
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// 平台候选扫描：环境变量 / 注册表 / 高优先级目录 / macOS java_home / PATH
/// 由 `qomicex-platform` 枚举并解析到 `bin/java`，这里只做校验与来源映射。
fn search_platform_candidates(
    results: &Mutex<Vec<JavaResult>>,
    discovered_paths: &Mutex<HashSet<String>>,
    options: &JavaSearchOptions,
) {
    let Some(platform) = qomicex_platform::Platform::current().ok() else {
        return;
    };
    for candidate in platform.java.candidates() {
        let label = match &candidate.source {
            qomicex_platform::JavaCandidateSource::Env(name) => name.clone(),
            qomicex_platform::JavaCandidateSource::Registry(key) => format!("Registry:{key}"),
            qomicex_platform::JavaCandidateSource::HighPriority(base) => {
                format!("HighPriority:{base}")
            }
            qomicex_platform::JavaCandidateSource::JavaHome => "JavaHome".to_string(),
            qomicex_platform::JavaCandidateSource::Path => "PATH".to_string(),
            qomicex_platform::JavaCandidateSource::Bundled => "Bundled".to_string(),
        };
        add_java_if_valid(
            &candidate.java_path.to_string_lossy(),
            results,
            discovered_paths,
            options,
            &label,
        );
    }
}

/// Minecraft runtime 扫描（源：`SearchMinecraftRuntime`）：
/// `GameDir/runtime/{平台目录}/{版本目录}`，版本目录命中 java → AddJavaIfValid("MinecraftRuntime")。
/// 外层按平台目录并行（4 worker），内层逐版本目录串行（与源 Parallel.ForEach 结构一致）。
fn search_minecraft_runtime(
    game_dir: &str,
    results: &Mutex<Vec<JavaResult>>,
    discovered_paths: &Mutex<HashSet<String>>,
    options: &JavaSearchOptions,
) {
    let runtime_path = Path::new(game_dir).join("runtime");
    if !runtime_path.is_dir() {
        return;
    }

    let Ok(entries) = std::fs::read_dir(&runtime_path) else {
        eprintln!("扫描 Minecraft runtime 失败");
        return;
    };
    let platform_dirs: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();

    for_each_parallel(&platform_dirs, |platform_dir| {
        let Ok(version_entries) = std::fs::read_dir(platform_dir) else {
            eprintln!("扫描 Minecraft runtime {platform_dir} 失败: 读取目录失败");
            return;
        };
        for version_entry in version_entries {
            let Ok(version_entry) = version_entry else {
                continue;
            };
            if !version_entry.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let version_dir = version_entry.path().to_string_lossy().into_owned();
            if let Some(java_path) = get_java_executable_path(&version_dir) {
                add_java_if_valid(
                    &java_path,
                    results,
                    discovered_paths,
                    options,
                    "MinecraftRuntime",
                );
            }
        }
    });
}

/// 校验并收集 Java（源：`AddJavaIfValid`）。
///
/// 1. GetFullPath（→ normalize_path）→ 已发现则跳过（去重，源为一次原子
///    ContainsKey+写入，此处同一锁内完成）；
/// 2. GetJavaInfo 探测（失败 → UnknownError 状态也照常收集）；
/// 3. IncludeJRE / IncludeJDK 过滤（Type == Unknown 不参与过滤，与源一致）。
fn add_java_if_valid(
    java_path: &str,
    results: &Mutex<Vec<JavaResult>>,
    discovered_paths: &Mutex<HashSet<String>>,
    options: &JavaSearchOptions,
    discovered_by: &str,
) {
    let normalized_path = normalize_path(java_path);

    {
        let mut discovered = discovered_paths.lock().unwrap();
        if discovered.contains(&normalized_path) {
            return;
        }
        discovered.insert(normalized_path.clone());
    }

    let Some(java_info) = get_java_info(&normalized_path, discovered_by) else {
        return;
    };

    if !options.include_jre && java_info.r#type == JavaType::JRE {
        return;
    }
    if !options.include_jdk && java_info.r#type == JavaType::JDK {
        return;
    }

    results.lock().unwrap().push(java_info);
}

/// 探测单个 Java 可执行文件（源：`GetJavaInfo`，逐字保留）。
///
/// - 文件不存在 → InvalidPath；javaHome（父父目录）缺失 → InvalidPath；
/// - 无 release 文件 → MissingReleaseFile + 命令回退；
/// - 解析 JAVA_VERSION / JAVA_RUNTIME_NAME / OS_ARCH / IMPLEMENTOR 四行
///   （`Split('=')[1]` → `.split('=').nth(1)`，值含 '=' 时丢后续段，bug-for-bug；
///   Trim('"') → `trim_matches('"')`）；IMPLEMENTOR ≠ "Oracle Corporation" 时
///   名称前缀实现商；Type 未知时按 jre/ include/ bin/javac(.exe) 判 JDK/JRE；
/// - 读取失败 → CorruptedReleaseFile + 命令回退。
fn get_java_info(java_path: &str, discovered_by: &str) -> Option<JavaResult> {
    let mut java_info = JavaResult {
        path: java_path.to_string(),
        major_version: 0,
        version: String::new(),
        state: JavaState::UnknownError,
        arch: String::new(),
        r#type: JavaType::Unknown,
        discovered_by: discovered_by.to_string(),
        name: "Java".to_string(),
    };

    if !Path::new(java_path).is_file() {
        java_info.state = JavaState::InvalidPath;
        return Some(java_info);
    }

    let Some(java_home) = Path::new(java_path).parent().and_then(Path::parent) else {
        java_info.state = JavaState::InvalidPath;
        return Some(java_info);
    };
    let java_home = java_home.to_string_lossy().into_owned();

    let release_file = Path::new(&java_home).join("release");
    if !release_file.is_file() {
        java_info.state = JavaState::MissingReleaseFile;
        if try_get_version_from_command(&mut java_info) {
            java_info.state = JavaState::Valid;
        }
        return Some(java_info);
    }

    match std::fs::read_to_string(&release_file) {
        Ok(content) => {
            for line in content.lines() {
                if line.starts_with("JAVA_VERSION=") {
                    let value = line.split('=').nth(1).unwrap_or_default();
                    let version = value.trim_matches('"');
                    java_info.version = version.to_string();
                    java_info.major_version = get_normalized_major_version(version);
                    java_info.name = format!("Java {version}");
                } else if line.starts_with("JAVA_RUNTIME_NAME=") {
                    let value = line.split('=').nth(1).unwrap_or_default();
                    let runtime_name = value.trim_matches('"');
                    if runtime_name.contains("JDK") {
                        java_info.r#type = JavaType::JDK;
                    } else if runtime_name.contains("JRE") {
                        java_info.r#type = JavaType::JRE;
                    }
                } else if line.starts_with("OS_ARCH=") {
                    let value = line.split('=').nth(1).unwrap_or_default();
                    java_info.arch = value.trim_matches('"').to_string();
                } else if line.starts_with("IMPLEMENTOR=") {
                    let value = line.split('=').nth(1).unwrap_or_default();
                    let implementor = value.trim_matches('"');
                    if !implementor.is_empty() && implementor != "Oracle Corporation" {
                        java_info.name = format!("{implementor} {}", java_info.name);
                    }
                }
            }

            if java_info.r#type == JavaType::Unknown {
                let javac = if cfg!(windows) { "javac.exe" } else { "javac" };
                if Path::new(&java_home).join("jre").is_dir()
                    || Path::new(&java_home).join("include").is_dir()
                    || Path::new(&java_home).join("bin").join(javac).is_file()
                {
                    java_info.r#type = JavaType::JDK;
                } else {
                    java_info.r#type = JavaType::JRE;
                }
            }
            java_info.state = JavaState::Valid;
        }
        Err(_) => {
            java_info.state = JavaState::CorruptedReleaseFile;
            if try_get_version_from_command(&mut java_info) {
                java_info.state = JavaState::Valid;
            }
        }
    }

    Some(java_info)
}

/// 版本号归一为大版本（源：`GetNormalizedMajorVersion`，逐字保留）：
/// 1.8 → 8（"1." 前缀 + 第二位数字）；空白 → -1；解析失败 → -1。
fn get_normalized_major_version(version: &str) -> i32 {
    if version.trim().is_empty() {
        return -1;
    }

    let parts: Vec<&str> = version.split('.').collect();
    if parts[0] == "1" && parts.len() > 1 {
        if let Ok(legacy_major) = parts[1].parse::<i32>() {
            return legacy_major;
        }
    }

    if let Ok(major) = parts[0].parse::<i32>() {
        return major;
    }

    -1
}

/// 从运行时的 `release` 文件读 Java 大版本（`1.8.0_392` → 8，`21.0.1` → 21）。
///
/// 符号链接/包装脚本先 canonicalize 到真实可执行文件，再据其定位 JAVA_HOME。
/// 读不到 `release`、缺 `JAVA_VERSION=` 或版本非法 → None；
/// 内部哨兵值 `-1` 不当作成功结果暴露。
pub(crate) fn java_major_from_path(java_path: &Path) -> Option<i32> {
    let resolved = std::fs::canonicalize(java_path).unwrap_or_else(|_| java_path.to_path_buf());
    let home = resolved.parent()?.parent()?;
    let release = std::fs::read_to_string(home.join("release")).ok()?;
    let line = release
        .lines()
        .find_map(|line| line.strip_prefix("JAVA_VERSION="))?;
    parse_java_major(line.trim().trim_matches('"'))
}

/// 版本号取大版本：按 `.`/`_`/`-` 分段，`1.x` 取次段（`1.8.0_392` → 8），
/// 单独 `1` 仍为 1，非法/缺失段 → None。
fn parse_java_major(version: &str) -> Option<i32> {
    let mut segments = version.split(['.', '_', '-']);
    let first = segments.next()?.parse::<i32>().ok()?;
    if first == 1 {
        match segments.next() {
            Some(legacy) => legacy.parse::<i32>().ok(),
            None => Some(1),
        }
    } else {
        Some(first)
    }
}

/// 命令回退获取版本（源：`TryGetVersionFromCommand`）：spawn `java -version`，
/// 读 stderr（java -version 输出到 stderr），解析引号内版本号；
/// 命中 → Version/MajorVersion/Name(`Java {version}`)。
///
/// 同时尝试检测 JDK/JRE 类型：通过 `java -version` 输出关键字或检查 `javac` 是否存在。
///
/// 超时差异：源 `ReadToEnd` 阻塞读 stderr → `WaitForExit(5000)` 超时**不杀进程**
/// （.NET 会泄漏悬挂 java 进程）；本实现 5 秒后 `child.kill()` 并回收读线程，
/// 防止进程悬挂时 join 永久阻塞。stderr 在子线程读取避免管道填满死锁。
///
/// 返回 true 表示成功获取版本（可设为 Valid），false 表示失败。
fn try_get_version_from_command(java_info: &mut JavaResult) -> bool {
    use std::io::Read;
    use std::path::Path;
    use std::process::{Command, Stdio};

    let java_path = &java_info.path;

    let Ok(mut child) = Command::new(java_path)
        .arg("-version")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    else {
        eprintln!("通过命令获取 Java 版本失败: 无法启动进程");
        return false;
    };

    let stderr = child.stderr.take();
    let reader = std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let mut buf = String::new();
                if let Some(mut stderr) = stderr {
                    let _ = stderr.read_to_string(&mut buf);
                }
                buf
            })
            .join()
    });

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) | Err(_) => {}
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }

    let output = reader.unwrap_or_default();

    if output.is_empty() {
        return false;
    }

    let mut detected_type = None;
    let mut parsed_version: Option<String> = None;

    for line in output.lines() {
        if line.contains("version") && parsed_version.is_none() {
            if let Some(version) = match_quoted_version(line) {
                parsed_version = Some(version);
            } else if let Some(version) = match_quoted_version_lenient(line) {
                parsed_version = Some(version);
            }
        }
        let lower = line.to_lowercase();
        if lower.contains("jdk") || lower.contains("java development kit") {
            detected_type = Some(crate::models::java::JavaType::JDK);
        } else if lower.contains("jre") || lower.contains("java runtime") {
            detected_type = Some(crate::models::java::JavaType::JRE);
        }
    }

    if let Some(version) = parsed_version {
        java_info.version = version.clone();
        java_info.major_version = get_normalized_major_version(&version);
        java_info.name = format!("Java {version}");
    } else {
        return false;
    }

    if detected_type.is_none() {
        if let Some(java_home) = Path::new(java_path).parent().and_then(Path::parent) {
            let javac = if cfg!(windows) { "javac.exe" } else { "javac" };
            if java_home.join("bin").join(javac).is_file()
                || java_home.join("include").is_dir()
                || java_home.join("jre").is_dir()
            {
                detected_type = Some(crate::models::java::JavaType::JDK);
            } else {
                detected_type = Some(crate::models::java::JavaType::JRE);
            }
        }
    }

    if let Some(t) = detected_type {
        java_info.r#type = t;
    }

    true
}

/// 宽松版本解析：允许下划线（如 1.8.0_502）、额外构建信息。
/// 仅在严格解析失败时作为二次尝试使用。
fn match_quoted_version_lenient(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'"' {
            let mut end = pos + 1;
            let mut i = end;
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'_') {
                i += 1;
            }
            if i == end {
                pos += 1;
                continue;
            }
            end = i;
            loop {
                let mut k = end;
                if k < bytes.len() && bytes[k] == b':' {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'.' {
                    k += 1;
                } else {
                    break;
                }
                let digits_start = k;
                while k < bytes.len() && (bytes[k].is_ascii_digit() || bytes[k] == b'_') {
                    k += 1;
                }
                if k == digits_start {
                    break;
                }
                end = k;
            }
            if end < bytes.len() && bytes[end] == b'"' {
                return Some(line[pos + 1..end].to_string());
            }
        }
        pos += 1;
    }
    None
}

/// 源正则 `"(\d+(:?\.\d+)*)"` 的手工等价解析（bug-for-bug，特殊兼容）。
///
/// .NET 语义要点：
/// - `(:?…)` 不是非捕获组——`(:?` 实为组内**可选冒号** `:?` 后跟 `\.` → 每段为 `(:?\.\d+)`；
/// - 引号后必须紧跟数字（`\d+` 至少 1 位）；组后必须紧跟 `"`；
/// - `1.8.0_392` 因 `_392` 不满足 `(:?\.\d+)` → **与源一致不匹配**；
/// - 最左最长匹配：从每个 `"` 位置贪心取最长，其后是 `"` 才算命中
///   （较短回溯不可能以 `"` 结尾——引号不是 `(:?\.\d+)` 的起始字符）。
fn match_quoted_version(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() {
        if bytes[pos] == b'"' {
            let mut end = pos + 1;
            let mut i = end;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i == end {
                pos += 1;
                continue; // 引号后无数字 → `\d+` 失败，.NET 引擎同样不匹配
            }
            end = i;
            loop {
                let mut k = end;
                if k < bytes.len() && bytes[k] == b':' {
                    k += 1;
                }
                if k < bytes.len() && bytes[k] == b'.' {
                    k += 1;
                } else {
                    break;
                }
                let digits_start = k;
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                if k == digits_start {
                    break;
                }
                end = k;
            }
            if end < bytes.len() && bytes[end] == b'"' {
                return Some(line[pos + 1..end].to_string());
            }
        }
        pos += 1;
    }
    None
}

/// 探测 javaHome/bin 下的 java 可执行文件（源：`GetJavaExecutablePath`）：
/// Windows 为 java.exe，其余平台为 java；bin 目录不存在或文件不存在 → None。
fn get_java_executable_path(java_home: &str) -> Option<String> {
    let bin_dir = Path::new(java_home).join("bin");
    if !bin_dir.is_dir() {
        return None;
    }

    let java_name = if cfg!(windows) { "java.exe" } else { "java" };
    let java_path = bin_dir.join(java_name);
    if java_path.is_file() {
        Some(java_path.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// 有效驱动器列表（源：`GetValidDrives`）。
///
/// - Windows：A-Z 盘符枚举 + GetDriveTypeW 类型过滤 + 根目录可访问性（近似 IsReady）；
/// - Linux/Android：逐字返回 `/`、`/home`、`/opt`、`/usr`（不校验存在性，BFS 自行吞错）；
/// - **macOS：不返回全盘根**（平台适配决策，见 ADR）：BFS 从 `/` 遍历会触碰
///   TCC 保护目录（Desktop/Documents/Library/Containers/外接卷等），每个未授权
///   类别触发一次系统权限弹窗；macOS Java 安装位置高度标准化，已由
///   `qomicex-platform` 的 Java 候选（高优先级目录 + `/usr/libexec/java_home -V`）覆盖，全盘扫描收益≈0；
/// - 其余平台：空。
fn get_valid_drives(include_network_drives: bool) -> Vec<String> {
    let mut drives = get_windows_drives(include_network_drives);
    if cfg!(any(target_os = "linux", target_os = "android")) {
        drives.push("/".to_string());
        drives.push("/home".to_string());
        drives.push("/opt".to_string());
        drives.push("/usr".to_string());
    }
    drives
}

// Win32 GetDriveTypeW（kernel32，零依赖 FFI；edition 2024 unsafe extern 语法）。
#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    #[link_name = "GetDriveTypeW"]
    fn get_drive_type_w(lp_root_path_name: *const u16) -> u32;
}

/// Windows 驱动器枚举（对应 `DriveInfo.GetDrives()` + IsReady + DriveType 过滤，逐字保留）。
///
/// 源过滤顺序：`!IsReady → continue`；`!includeNetworkDrives && Network → continue`；
/// `CDRom / Removable → continue`。本实现：
/// - DRIVE_NO_ROOT_DIR(1) → 不存在，跳过；DRIVE_REMOVABLE(2) / DRIVE_CDROM(5) → 跳过；
/// - DRIVE_REMOTE(4) → include_network_drives=false 时跳过；
/// - IsReady ≈ 根目录 `fs::metadata` 成功（断开的网络盘/无介质 → 失败 → 跳过，
///   与源行为一致；介质刚弹出的竞态窗口存在，可接受）。
#[cfg(windows)]
fn get_windows_drives(include_network_drives: bool) -> Vec<String> {
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;

    let mut drives = Vec::new();
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", char::from(letter));
        let root_wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
        let drive_type = unsafe { get_drive_type_w(root_wide.as_ptr()) };

        match drive_type {
            0 | DRIVE_NO_ROOT_DIR => continue,
            DRIVE_REMOVABLE | DRIVE_CDROM => continue,
            DRIVE_REMOTE => {
                if !include_network_drives {
                    continue;
                }
            }
            _ => {}
        }

        if std::fs::metadata(&root).is_err() {
            continue;
        }
        drives.push(root);
    }
    drives
}

/// 非 Windows 空实现（源 Windows 分支在其余平台不执行）。
#[cfg(not(windows))]
fn get_windows_drives(_include_network_drives: bool) -> Vec<String> {
    Vec::new()
}

/// 目录是否隐藏（源：`File.GetAttributes` 的 `FileAttributes.Hidden` 位，Windows 专用）。
/// 元数据读取失败 → false（源抛异常后由外层 catch 吞掉 → 跳过该目录；
/// 差异：此处继续处理其余目录，仅影响目录删除竞态窗口）。
#[cfg(windows)]
fn is_hidden(path: &Path) -> bool {
    use std::os::windows::fs::MetadataExt;
    std::fs::metadata(path)
        .map(|m| m.file_attributes() & 0x2 != 0)
        .unwrap_or(false)
}

/// 非 Windows 恒 false（源 FileAttributes.Hidden 在 Unix 恒为 Normal）。
#[cfg(not(windows))]
fn is_hidden(_path: &Path) -> bool {
    false
}

/// 并行遍历（对应 `Parallel.ForEach` + `MaxDegreeOfParallelism = 4`）。
///
/// std::thread::scope + 原子工作索引：恰好 4 个 worker 并发取任务
/// （条目不足 4 时按实际条数）；所有失败由回调内部吞掉/记录（源语义）。
fn for_each_parallel<T, F>(items: &[T], f: F)
where
    T: Sync,
    F: Fn(&T) + Sync,
{
    use std::sync::atomic::{AtomicUsize, Ordering};

    let workers = items.len().min(4);
    if workers == 0 {
        return;
    }

    let next = AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= items.len() {
                        break;
                    }
                    f(&items[index]);
                }
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_virtual_fs_prefixes_match_exactly() {
        assert!(is_unix_virtual_fs("/dev"));
        assert!(is_unix_virtual_fs("/dev/fd/34"));
        assert!(is_unix_virtual_fs("/proc"));
        assert!(is_unix_virtual_fs("/proc/self"));
        assert!(is_unix_virtual_fs("/sys"));
        assert!(is_unix_virtual_fs("/sys/kernel"));
        assert!(is_unix_virtual_fs("/run"));
        assert!(is_unix_virtual_fs("/run/user/1000"));
    }

    #[test]
    fn unix_virtual_fs_does_not_misfire_on_normal_paths() {
        assert!(!is_unix_virtual_fs("/devtools"));
        assert!(!is_unix_virtual_fs("/procedures"));
        assert!(!is_unix_virtual_fs("/system"));
        assert!(!is_unix_virtual_fs("/runtime"));
        assert!(!is_unix_virtual_fs("/usr"));
        assert!(!is_unix_virtual_fs("/opt/java"));
        assert!(!is_unix_virtual_fs("C:\\dev"));
    }

    #[test]
    fn should_exclude_keeps_existing_rules() {
        let excludes: HashSet<String> = EXCLUDED_PATHS.clone();
        assert!(should_exclude("/home/u/.gradle", ".gradle", &excludes));
        assert!(!should_exclude("/home/u/.jdks", ".jdks", &excludes));
        assert!(!should_exclude(
            "/Library/Java/JavaVirtualMachines",
            "JavaVirtualMachines",
            &excludes
        ));
    }

    #[cfg(unix)]
    #[test]
    fn should_exclude_rejects_virtual_fs_paths() {
        let excludes: HashSet<String> = EXCLUDED_PATHS.clone();
        assert!(should_exclude("/dev/fd/34", "34", &excludes));
        assert!(should_exclude("/proc/self", "self", &excludes));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_deep_scan_has_no_full_disk_roots() {
        let drives = get_valid_drives(false);
        assert!(drives.is_empty());
    }

    #[test]
    fn parse_java_major_handles_separators_and_legacy() {
        assert_eq!(parse_java_major("1.8.0_392"), Some(8));
        assert_eq!(parse_java_major("21.0.1"), Some(21));
        assert_eq!(parse_java_major("21-ea"), Some(21));
        assert_eq!(parse_java_major("17"), Some(17));
        assert_eq!(parse_java_major("1"), Some(1));
        assert_eq!(parse_java_major(""), None);
        assert_eq!(parse_java_major("abc"), None);
        assert_eq!(parse_java_major("1.x"), None);
        // 内部哨兵不参与：空版本仍是 -1，不会被当成合法大版本
        assert_eq!(get_normalized_major_version(""), -1);
    }

    #[test]
    fn java_major_is_read_from_release_file() {
        let root = std::env::temp_dir().join(format!("qomicex-java-major-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        let home = root.join("runtime-a");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::write(
            home.join("release"),
            "IMPLEMENTOR=\"Temurin\"\nJAVA_VERSION=\"21.0.1\"\n",
        )
        .unwrap();
        let exe = home
            .join("bin")
            .join(if cfg!(windows) { "java.exe" } else { "java" });
        std::fs::write(&exe, b"").unwrap();
        assert_eq!(java_major_from_path(&exe), Some(21));

        // 版本只能来自 release 内容，目录名不参与。
        let legacy = root.join("runtime-b");
        std::fs::create_dir_all(legacy.join("bin")).unwrap();
        std::fs::write(legacy.join("release"), "JAVA_VERSION=\"1.8.0_392\"\n").unwrap();
        let legacy_exe = legacy.join("bin").join("java");
        std::fs::write(&legacy_exe, b"").unwrap();
        assert_eq!(java_major_from_path(&legacy_exe), Some(8));

        // 无 release → None
        let bare = root.join("bare");
        std::fs::create_dir_all(bare.join("bin")).unwrap();
        let bare_exe = bare.join("bin").join("java");
        std::fs::write(&bare_exe, b"").unwrap();
        assert_eq!(java_major_from_path(&bare_exe), None);

        assert_eq!(
            java_major_from_path(&root.join("missing").join("java")),
            None
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn java_major_follows_symlinked_wrapper() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("qomicex-java-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("real");
        std::fs::create_dir_all(home.join("bin")).unwrap();
        std::fs::write(home.join("release"), "JAVA_VERSION=\"17.0.9\"\n").unwrap();
        std::fs::write(home.join("bin").join("java"), b"").unwrap();

        let wrapper_dir = root.join("wrapper").join("bin");
        std::fs::create_dir_all(&wrapper_dir).unwrap();
        let link = wrapper_dir.join("java");
        symlink(home.join("bin").join("java"), &link).unwrap();
        assert_eq!(java_major_from_path(&link), Some(17));

        let _ = std::fs::remove_dir_all(&root);
    }
}
