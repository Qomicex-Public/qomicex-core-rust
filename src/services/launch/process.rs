// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! 进程启动 + natives 处理（B8，对应 LaunchExecutor.cs 的启动/进程/natives 部分）
//!
//! 拆分说明：源文件 Qomicex.Core.AOT/Services/LaunchExecutor.cs（835 行）按职责拆为两个文件：
//! - jvm_args.rs（另一 Translator）：`struct LaunchExecutor` 定义 + 参数组装方法
//!   （SelectParams / GetJVMParams / GetGameParams / GetClassPath / GetMainClass / NormalizeArg 等）
//! - 本文件（process.rs）：进程启动与 natives 处理（LaunchAsync / KillAsync / GetNativePath /
//!   UnzipNatives / IsForeignArchDir / FlattenNatives / ParseJavaLibraryPath / GetNatives /
//!   ParseGameJson，另含 catch 块使用的 GetDataDir）
//!
//! 协同契约（假定 jvm_args.rs 提供，签名详见翻译日志 p34）：
//! - `select_params(&self, options: &LaunchOptions) -> Result<Vec<String>, Error>`
//! - `get_jvm_params(&self, options: &LaunchOptions) -> Result<Vec<String>, Error>`
//! - `normalize_arg(&self, value: &str) -> String`
//! - GameRoot 覆盖统一约定：源在 LaunchAsync 开头持久修改 `_gameDir` 字段（originalGameDir
//!   未恢复）；Rust `&self` 不可变，本文件与 jvm_args.rs 统一按"`options.game_root` 非空则
//!   覆盖 `self.game_dir`"处理（见 `effective_game_dir`），jvm_args.rs 读取版本 JSON / classpath
//!   时同样需遵守，否则带 GameRoot 启动时参数路径错误。
//!
//! 关键偏差（详见翻译日志 p34）：
//! - 源从不抛异常——失败以 `LaunchResult{Success=false, ProcessId=-1}` 表达；Rust 按
//!   api/launch.rs 契约以 `Err(Error)` 表达，消息保留"启动失败,{ex.Message}"模式，
//!   并保留 catch 块对 `logs/launch-errors.log` 的写入。
//! - 源 `Task.Run` 线程池；Rust 直接在 async 上下文执行阻塞代码（调用方应使用多线程 runtime）。
//! - 源输出回调（OnOutput/OnError/OnExit）在 B1 模型已省略；源本身只写控制台，
//!   此处同样直接写控制台，不转 event.rs 事件。

use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use tokio::sync::broadcast;

use crate::api::version::VersionLocator as _;
use crate::error::Error;
use crate::models::download::DownloadMirror;
use crate::models::launch::{LaunchOptions, LaunchResult};
use crate::models::version_metadata::Library;
use crate::services::launch::jvm_args::LaunchExecutor;
use crate::services::version::locator::DefaultVersionLocator;
use crate::util::file_helper::unzip;
use crate::util::lib_helper::{
    check_libs_ver, is_natives, is_rule_suitable, maven_to_path, merge_libraries, remove_libraries,
};
use crate::util::platform::{get_arch, get_current_arch, get_current_os_name};

/// 一行游戏进程输出（供启动器后端实时日志推送）。
#[derive(Debug, Clone)]
pub struct GameLogLine {
    /// 产生该输出的游戏进程 PID。
    pub pid: i32,
    /// true = stdout，false = stderr。
    pub is_stdout: bool,
    /// 去掉行尾换行后的内容。
    pub text: String,
}

/// 全局游戏输出总线。`forward_pipe` 读取子进程 stdout/stderr 的每一行都会广播到这里，
/// 启动器后端可订阅后按 PID 归属到实例并实时推送。独立于 `LaunchOptions` 模型，
/// 避免给公开串行化模型引入非串行化字段。
static GAME_LOG_TX: OnceLock<broadcast::Sender<GameLogLine>> = OnceLock::new();

fn game_log_tx() -> broadcast::Sender<GameLogLine> {
    GAME_LOG_TX
        .get_or_init(|| {
            let (tx, _rx) = broadcast::channel(1024);
            tx
        })
        .clone()
}

/// 订阅所有游戏进程的实时输出（每实例归属由订阅方按 `GameLogLine::pid` 关联）。
pub fn subscribe_game_log() -> broadcast::Receiver<GameLogLine> {
    game_log_tx().subscribe()
}

/// JVM 日志可能早于 handle 返回；先缓冲，拿到 pid 后按原顺序补发。
#[derive(Default)]
struct LogGate {
    ready: std::sync::atomic::AtomicBool,
    pid: std::sync::atomic::AtomicI32,
    pending: std::sync::Mutex<Vec<qomicex_platform::LogLine>>,
}

impl LogGate {
    fn push(&self, line: qomicex_platform::LogLine) {
        if !self.ready.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok(mut pending) = self.pending.lock() {
                pending.push(line);
            }
            return;
        }
        let pid = self.pid.load(std::sync::atomic::Ordering::SeqCst);
        send_game_log(pid, line);
    }

    fn set_pid(&self, pid: i32) {
        self.pid.store(pid, std::sync::atomic::Ordering::SeqCst);
        self.ready.store(true, std::sync::atomic::Ordering::SeqCst);
        let pending = self
            .pending
            .lock()
            .map(|mut pending| std::mem::take(&mut *pending))
            .unwrap_or_default();
        for line in pending {
            send_game_log(pid, line);
        }
    }
}

fn send_game_log(pid: i32, line: qomicex_platform::LogLine) {
    let is_stdout = matches!(line.stream, qomicex_platform::LogStream::Stdout);
    if is_stdout {
        println!("[OUT] {}", line.text);
    } else {
        eprintln!("[ERR] {}", line.text);
    }
    let _ = game_log_tx().send(GameLogLine {
        pid,
        is_stdout,
        text: line.text,
    });
}

type GameHandle = std::sync::Arc<dyn qomicex_platform::JvmHandle>;

static GAME_HANDLES: OnceLock<
    std::sync::Mutex<
        std::collections::HashMap<i32, std::sync::Weak<dyn qomicex_platform::JvmHandle>>,
    >,
> = OnceLock::new();

fn game_handles() -> &'static std::sync::Mutex<
    std::collections::HashMap<i32, std::sync::Weak<dyn qomicex_platform::JvmHandle>>,
> {
    GAME_HANDLES.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn register_game_handle(pid: i32, handle: &GameHandle) {
    if let Ok(mut handles) = game_handles().lock() {
        handles.insert(pid, std::sync::Arc::downgrade(handle));
    }
}

fn unregister_game_handle(pid: i32) {
    if let Ok(mut handles) = game_handles().lock() {
        handles.remove(&pid);
    }
}

/// 先走平台句柄（Android 只能协作停止）；不在表里时回退桌面进程树结束。
fn stop_game_process(pid: i32) -> bool {
    let handle = game_handles()
        .lock()
        .ok()
        .and_then(|handles| handles.get(&pid).and_then(std::sync::Weak::upgrade));
    if let Some(handle) = handle {
        handle.request_stop();
        return true;
    }
    kill_tree(pid)
}

/// 同步运行一次 JVM（安装器/处理器），日志丢弃，只返回退出信息。
///
/// 安装器是阻塞调用，与迁移前的 `run_install_process` 一致。
pub(crate) fn run_jvm_blocking(
    plan: qomicex_platform::JvmLaunchPlan,
) -> Result<qomicex_platform::ProcessExit, Error> {
    let platform = qomicex_platform::Platform::current().map_err(|error| Error::Params {
        message: format!("平台未初始化: {error}"),
        source: None,
    })?;
    if !platform.jvm.supported() {
        return Err(Error::Params {
            message: "当前平台不支持 JVM 启动".to_string(),
            source: None,
        });
    }
    let sink: std::sync::Arc<dyn Fn(qomicex_platform::LogLine) + Send + Sync> =
        std::sync::Arc::new(|_| {});
    let handle = platform
        .jvm
        .launch(plan, sink)
        .map_err(|error| Error::Params {
            message: format!("启动安装进程失败: {error}"),
            source: None,
        })?;
    handle.wait().map_err(|error| Error::Params {
        message: format!("等待安装进程失败: {error}"),
        source: None,
    })
}

/// 游戏进程退出事件（供启动器后端崩溃检测：按 `pid` 关联实例，`code` 判定崩溃）。
#[derive(Debug, Clone)]
pub struct GameExitEvent {
    /// 退出的游戏进程 PID。
    pub pid: i32,
    /// 进程退出码；被信号终止等无退出码场景记为 -1。
    pub code: i32,
}

/// 全局进程退出总线（容量 64：退出事件低频，足够缓冲订阅方短暂繁忙）。
static GAME_EXIT_TX: OnceLock<broadcast::Sender<GameExitEvent>> = OnceLock::new();

fn game_exit_tx() -> broadcast::Sender<GameExitEvent> {
    GAME_EXIT_TX
        .get_or_init(|| {
            let (tx, _rx) = broadcast::channel(64);
            tx
        })
        .clone()
}

/// 订阅所有游戏进程的退出事件（每实例归属由订阅方按 `GameExitEvent::pid` 关联）。
pub fn subscribe_game_exit() -> broadcast::Receiver<GameExitEvent> {
    game_exit_tx().subscribe()
}

/// 启动执行器实现（源：`internal sealed class LaunchExecutor : ILaunchExecutor` 的
/// LaunchAsync / KillAsync 部分；struct 定义与参数组装方法在 jvm_args.rs）。
#[async_trait]
impl crate::api::launch::LaunchExecutor for LaunchExecutor {
    /// 以给定选项启动游戏进程（源：`LaunchAsync`）。
    ///
    /// 流程：覆盖游戏目录（GameRoot）→ 预热版本元数据缓存（源 meta 未使用，仅触发扫描）→
    /// 解压 natives → 组装参数（jvm_args.rs）→ spawn java 进程 → 后台任务读输出管道并等待
    /// 退出 → 立即返回 `LaunchResult{Success=true, ProcessId, Message="进程已启动: {pid}"}`。
    /// 失败（源 catch 块）：写入 `logs/launch-errors.log` 后以 `Err` 返回。
    async fn launch(&self, options: LaunchOptions) -> Result<LaunchResult, Error> {
        // 源：var originalGameDir = _gameDir;（赋值后从未使用，保留以对齐行为；
        // 覆盖语义见 effective_game_dir）
        let _original_game_dir = &self.game_dir;

        // 源：var locator = new DefaultVersionLocator(_gameDir);
        //      var meta = locator.GetVersionMetadata(launchOptions.Version);
        // meta 在 LaunchAsync 中未被使用（仅预热 locator 缓存），此处保留调用以对齐行为。
        // 该调用在源中位于 try 之外（异常会直接使任务故障），Rust 侧 locator 构造与
        // get_version_metadata 均无错误路径（B6 已定），故无 Err 分支。
        {
            let locator = DefaultVersionLocator::new(
                self.effective_game_dir(&options),
                DownloadMirror::Official,
            );
            let _meta = locator.get_version_metadata(&options.version);
        }

        // 源 try { ... } catch (Exception ex) { 写日志; 返回失败 LaunchResult }：
        // Rust 以 Err(Error) 表达失败，日志写入保留（尽力而为）
        match self.launch_inner(&options).await {
            Ok(result) => Ok(result),
            Err(err) => {
                log_launch_error(&err);
                Err(err)
            }
        }
    }

    /// 按进程 ID 结束进程，返回是否成功结束（源：`KillAsync`）。
    ///
    /// 源语义：进程不存在（ArgumentException）或其他异常 → false，从不抛异常 → Rust 恒 Ok。
    /// Windows：`taskkill /PID {pid} /T /F`（对应 `Kill(true)` 杀整个进程树），找不到进程时
    /// taskkill 返回非零退出码 → false（对应 ArgumentException 分支）。
    /// Unix：`kill -0` 探测进程存在（对应 GetProcessById 抛异常）→ 递归收集子进程树
    /// （`ps -eo pid=,ppid=` 解析，从叶子到根 `kill -9`）→ 最后杀主进程。
    /// 进程树 kill 用子进程递归实现（Android toybox 的 ps 支持 -eo 输出格式）。
    async fn kill(&self, process_id: i32) -> Result<bool, Error> {
        // 子进程命令 / JVM 停止都是阻塞调用，移出 async worker。
        Ok(
            tokio::task::spawn_blocking(move || stop_game_process(process_id))
                .await
                .unwrap_or(false),
        )
    }

    fn kill_blocking(&self, process_id: i32) -> bool {
        stop_game_process(process_id)
    }
}

/// 同步结束整个进程树，返回是否成功结束（与 [`crate::api::launch::LaunchExecutor::kill`]
/// 同一实现）。进程不存在 → false（源 Process.GetProcessById 抛 ArgumentException）。
fn kill_tree(process_id: i32) -> bool {
    let pid = process_id.to_string();
    if cfg!(windows) {
        std::process::Command::new("taskkill")
            .args(["/PID", pid.as_str(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        // 先探测进程是否存在（源 Process.GetProcessById 不存在时抛 ArgumentException → false）
        let probe = std::process::Command::new("kill")
            .args(["-0", pid.as_str()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !probe {
            return false;
        }
        // 收集进程树（pid -> ppid），从叶子到根依次 kill -9
        let descendants = collect_descendants(process_id);
        let mut all_killed = true;
        for child in &descendants {
            let ok = std::process::Command::new("kill")
                .args(["-9", &child.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            all_killed &= ok;
        }
        let main_killed = std::process::Command::new("kill")
            .args(["-9", pid.as_str()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        all_killed && main_killed
    }
}

/// Unix 进程树收集：`ps -eo pid=,ppid=` 解析全部进程，BFS 收集目标进程的
/// 全部后代（含孙进程），返回从最深叶子到直接子进程的逆序列表。
/// 解析失败（ps 不可用/输出异常）返回空列表（仅杀主进程，保守降级）。
fn collect_descendants(root_pid: i32) -> Vec<i32> {
    let out = std::process::Command::new("ps")
        .args(["-eo", "pid=,ppid="])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();

    // pid -> Vec<child pid>
    let mut children: std::collections::HashMap<i32, Vec<i32>> = std::collections::HashMap::new();
    for line in out.lines() {
        let mut it = line.split_whitespace();
        if let (Some(pid), Some(ppid)) = (
            it.next().and_then(|v| v.parse::<i32>().ok()),
            it.next().and_then(|v| v.parse::<i32>().ok()),
        ) {
            children.entry(ppid).or_default().push(pid);
        }
    }

    // BFS 收集全部后代
    let mut descendants = Vec::new();
    let mut queue: Vec<i32> = children.get(&root_pid).cloned().unwrap_or_default();
    // 收集后用拓扑（叶子优先）排序：按深度降序
    let mut with_depth: Vec<(i32, usize)> = Vec::new();
    let mut depth = 0usize;
    while !queue.is_empty() {
        let mut next = Vec::new();
        for pid in &queue {
            with_depth.push((*pid, depth));
            if let Some(grand) = children.get(pid) {
                next.extend(grand.iter().copied());
            }
        }
        queue = next;
        depth += 1;
    }
    // 按深度降序（叶子先杀）
    with_depth.sort_by_key(|(_, d)| std::cmp::Reverse(*d));
    descendants.extend(with_depth.into_iter().map(|(pid, _)| pid));
    descendants
}

impl LaunchExecutor {
    /// 内部启动流程（源 LaunchAsync 的 try 块；异常经 ? 向上传播，由 launch 统一处理）。
    async fn launch_inner(&self, options: &LaunchOptions) -> Result<LaunchResult, Error> {
        let game_dir = self.effective_game_dir(options);

        // 解压 natives（源：UnzipNatives(launchOptions)）；先上报细分阶段供宿主展示
        if let Some(cb) = options.on_stage.as_ref() {
            cb("natives");
        }
        self.unzip_natives(options)?;

        // 拼接参数（源：SelectParams(launchOptions) —— jvm_args.rs 协同提供）
        if let Some(cb) = options.on_stage.as_ref() {
            cb("params");
        }
        let split = self.select_params_split(options)?;

        // 源：FileName = NormalizeArg(launchOptions.JavaOptions?.JavaPath ?? "java")
        let java_path = options
            .java_options
            .as_ref()
            .map(|j| j.java_path.as_str())
            .unwrap_or("java");
        let file_name = crate::services::launch::jvm_args::normalize_arg(java_path);
        // ⚠️ 偏差：normalize_arg 对含空格路径加外层引号；平台层直接用该路径启动，
        // 带引号的 exe 路径会被 CreateProcess/execvp 拒绝 → 统一在此去引号（见日志 p34）
        let file_name = file_name.trim_matches('"').to_string();

        // 源：WorkingDirectory = VersionIsolation ? gameDir/versions/version : gameDir
        let working_dir = if options.version_isolation {
            Path::new(&game_dir).join("versions").join(&options.version)
        } else {
            Path::new(&game_dir).to_path_buf()
        };

        // 源：Console.Error.WriteLine($"> {NormalizeArg(...)} {paramsStr}")
        let mut display_params = split.jvm_args.clone();
        display_params.push(split.main_class.clone());
        display_params.extend(split.game_args.clone());
        eprintln!("> {} {}", file_name, display_params.join(" "));

        let platform = qomicex_platform::Platform::current().map_err(|error| Error::Params {
            message: format!("平台未初始化: {error}"),
            source: None,
        })?;
        if !platform.jvm.supported() {
            return Err(Error::Params {
                message: "当前平台不支持 JVM 启动".to_string(),
                source: None,
            });
        }

        let plan = qomicex_platform::JvmLaunchPlan {
            java_home: crate::util::platform::java_home_from_executable(&file_name),
            target: qomicex_platform::LaunchTarget::MainClass {
                main_class: split.main_class,
                classpath: split.classpath,
                program_args: split.game_args,
            },
            jvm_args: split.jvm_args,
            env: Vec::new(),
            cwd: Some(working_dir),
            renderer_library: None,
        };

        // JVM 日志可能早于 handle 返回；先缓冲，拿到 pid 后按原顺序补发。
        let gate = std::sync::Arc::new(LogGate::default());
        let sink_gate = gate.clone();
        let log_sink = std::sync::Arc::new(move |line: qomicex_platform::LogLine| {
            sink_gate.push(line);
        });
        let handle = platform
            .jvm
            .launch(plan, log_sink)
            .map_err(|error| Error::Params {
                message: format!("启动失败,{error}"),
                source: None,
            })?;
        let process_id = handle.pid().map(|pid| pid as i32).unwrap_or(0);
        let handle: std::sync::Arc<dyn qomicex_platform::JvmHandle> = std::sync::Arc::from(handle);
        gate.set_pid(process_id);
        register_game_handle(process_id, &handle);

        // 源：process.Exited → 写退出码并广播退出事件；launch 仍立即返回。
        let wait_handle = handle;
        tokio::task::spawn_blocking(move || {
            match wait_handle.wait() {
                Ok(exit) => {
                    eprintln!("进程退出，代码: {}", exit.code);
                    let _ = game_exit_tx().send(GameExitEvent {
                        pid: process_id,
                        code: exit.code,
                    });
                }
                Err(error) => eprintln!("等待进程退出失败: {error}"),
            }
            unregister_game_handle(process_id);
        });

        Ok(LaunchResult {
            success: true,
            process_id,
            message: Some(format!("进程已启动: {process_id}")),
        })
    }

    /// 有效游戏目录（源 LaunchAsync 开头对 `_gameDir` 的覆盖规则：
    /// `if (!string.IsNullOrEmpty(GameRoot)) _gameDir = GameRoot`）。
    /// ⚠️ UNMAPPED：源为实例字段持久修改（同一实例后续调用沿用覆盖值）；Rust `&self`
    /// 不可变，按每次调用独立计算（见日志 p34）。
    /// pub(crate)：jvm_args.rs 全部路径拼接统一经此解析，保证每实例 game_root 覆盖生效
    /// （与源 `if (!string.IsNullOrEmpty(GameRoot)) _gameDir = GameRoot` 的字段变异语义对齐）。
    pub(crate) fn effective_game_dir(&self, options: &LaunchOptions) -> String {
        match &options.game_root {
            Some(root) if !root.is_empty() => root.clone(),
            _ => self.game_dir.clone(),
        }
    }

    /// 获取 natives 库的下载相对路径（源：`GetNativePath`，private static）。
    /// 优先取 downloads.classifiers 中按当前 OS/架构（`${arch}` → "64"/"32"）匹配的 artifact
    /// path；否则回退 `MavenToPath(native.Name)`。
    pub(crate) fn get_native_path(&self, library: &Library) -> String {
        if let Some(downloads) = &library.downloads {
            if let (Some(natives), Some(classifiers)) =
                (&library.natives, downloads.classifiers.as_ref())
            {
                let os_name = get_current_os_name();
                if let Some(classifier_template) = natives.get(os_name) {
                    let key = classifier_template.replace("${arch}", get_current_arch());
                    if let Some(artifact) = classifiers.get(&key) {
                        if let Some(p) = artifact.path.as_deref().filter(|p| !p.is_empty()) {
                            return p.to_string();
                        }
                    }
                }
            }
        }
        maven_to_path(&library.name)
    }

    /// 解压 natives 到版本隔离目录 + java.library.path 子目录（源：`UnzipNatives`）。
    ///
    /// 源签名返回 bool（恒 true，失败均经异常向上传播）；Rust 以 `Result<(), Error>` 表达
    /// 传播语义，成功为 `Ok(())`（等价恒 true）。Trace.WriteLine 日志 → eprintln!。
    pub(crate) fn unzip_natives(&self, options: &LaunchOptions) -> Result<(), Error> {
        let game_dir = self.effective_game_dir(options);
        let natives = self.get_natives(options);
        let natives_dir = Path::new(&game_dir)
            .join("versions")
            .join(&options.version)
            .join(format!("{}-natives", options.version))
            .to_string_lossy()
            .into_owned();

        if !natives.is_empty() {
            // 逐个解压 natives JAR 到 natives 目录（保留 JAR 内部目录结构）
            for native in &natives {
                let zip_file_path = Path::new(&game_dir)
                    .join("libraries")
                    .join(self.get_native_path(native));
                if zip_file_path.is_file() {
                    unzip(zip_file_path.to_str().unwrap_or_default(), &natives_dir);
                    eprintln!("已解压Natives: {}", native.name);
                } else {
                    eprintln!("Natives文件不存在: {}", zip_file_path.to_string_lossy());
                }
            }
        } else {
            eprintln!("没有需要解压的Natives文件");
        }

        // 同时解压到版本 JSON 中 java.library.path 指定的子目录（如果有）
        let java_lib_dir = self.parse_java_library_path(options, &natives_dir)?;
        if !java_lib_dir.is_empty() && java_lib_dir != natives_dir {
            let java_lib_path = Path::new(&java_lib_dir);
            // 清空后重新解压，避免上次残留（如错误架构）的库因"不覆盖"逻辑而无法被正确库替换
            if java_lib_path.is_dir() {
                // 源：try { Directory.Delete(javaLibDir, true); } catch { }
                let _ = fs::remove_dir_all(java_lib_path);
            }
            // 源：Directory.CreateDirectory（失败抛异常向上传播）
            fs::create_dir_all(java_lib_path).map_err(io_err)?;
            for native in &natives {
                let zip_file_path = Path::new(&game_dir)
                    .join("libraries")
                    .join(self.get_native_path(native));
                if zip_file_path.is_file() {
                    unzip(zip_file_path.to_str().unwrap_or_default(), &java_lib_dir);
                }
            }
            // 扁平化 java.library.path 子目录中的原生库文件
            // 源：Windows ? ".dll" : MacOS ? ".dylib" : ".so"
            let keep_ext = if cfg!(windows) {
                ".dll"
            } else if cfg!(target_os = "macos") {
                ".dylib"
            } else {
                ".so"
            };
            LaunchExecutor::flatten_natives(&java_lib_dir, keep_ext)?;
            eprintln!("已解压Natives到java.library.path子目录: {java_lib_dir}");
        }

        Ok(())
    }

    /// 判断目录名是否为"非当前主机架构"的架构目录（源：`IsForeignArchDir`，private static）。
    /// 新版 LWJGL natives jar 内按架构分目录打包（如 windows/x64、windows/arm64、windows/x86），
    /// 需要跳过非本机架构目录，否则扁平化时会把错误架构的库放入 java.library.path 导致无法加载。
    pub(crate) fn is_foreign_arch_dir(name: &str) -> bool {
        // 当前主机架构的所有别名（源 SystemHelper.GetArch() switch；忽略大小写）
        let host_aliases: &[&str] = match get_arch() {
            "x64" => &["x64", "x86_64", "x86-64", "amd64"],
            "arm64" => &["arm64", "aarch64"],
            "x86" => &["x86", "i386", "i686"],
            _ => &[],
        };
        // 所有已知架构目录名
        const KNOWN_ARCH: [&str; 11] = [
            "x64", "x86_64", "x86-64", "amd64", "arm64", "aarch64", "x86", "i386", "i686", "arm",
            "arm32",
        ];
        let is_known = KNOWN_ARCH.iter().any(|a| a.eq_ignore_ascii_case(name));
        let is_host = host_aliases.iter().any(|a| a.eq_ignore_ascii_case(name));
        // 是已知架构目录，但不属于当前主机架构 → 视为异构目录，需跳过
        is_known && !is_host
    }

    /// 将嵌套目录中的原生库文件（.so/.dll/.dylib）扁平化到其所在子目录的根
    /// （源：`FlattenNatives`，private static；IO 失败经异常传播 → Err）。
    pub(crate) fn flatten_natives(dir: &str, keep_ext: &str) -> Result<(), Error> {
        let dir_path = Path::new(dir);
        if !dir_path.is_dir() {
            return Ok(());
        }

        // 递归遍历所有子目录（跳过非当前主机架构的目录，避免错误架构的库覆盖正确架构）
        let sub_dirs = read_sub_dirs(dir_path)?;
        for sub_dir in &sub_dirs {
            if LaunchExecutor::is_foreign_arch_dir(file_name(sub_dir)) {
                continue;
            }
            LaunchExecutor::flatten_natives(sub_dir, keep_ext)?;
        }

        // 将当前目录子目录中的原生库文件移动到当前目录
        // （重新列目录：递归可能已删除被清空的子目录，与 C# 两轮 Directory.GetDirectories 一致）
        let sub_dirs = read_sub_dirs(dir_path)?;
        for sub_dir in &sub_dirs {
            if LaunchExecutor::is_foreign_arch_dir(file_name(sub_dir)) {
                continue;
            }
            let sub_path = Path::new(sub_dir);
            // 源：Directory.GetFiles(subDir)——仅文件
            for entry in fs::read_dir(sub_path).map_err(io_err)? {
                let entry = entry.map_err(io_err)?;
                let file_path = entry.path();
                if !file_path.is_file() {
                    continue;
                }
                // 源：Path.GetExtension（含前导点，如 ".dll"）
                let ext = file_path
                    .extension()
                    .map(|e| format!(".{}", e.to_string_lossy()))
                    .unwrap_or_default();
                if ext.eq_ignore_ascii_case(keep_ext) {
                    let dest_path = dir_path.join(file_path.file_name().unwrap_or_default());
                    // 源：File.Move（目标已存在则不移动，不覆盖）
                    if !dest_path.exists() {
                        fs::rename(&file_path, &dest_path).map_err(io_err)?;
                    }
                }
            }
            // 如果子目录为空则删除
            // 源：try { Directory.Delete(subDir); } catch { }（失败吞掉）
            let is_empty = sub_path
                .read_dir()
                .map(|mut d| d.next().is_none())
                .unwrap_or(false);
            if is_empty {
                let _ = fs::remove_dir(sub_path);
            }
        }
        Ok(())
    }

    /// 从 JVM 参数中解析 java.library.path（源：`ParseJavaLibraryPath`，private）。
    /// 遍历 GetJVMParams 结果，取首个含 "java.library.path"（忽略大小写）的参数，
    /// 截取首个 '=' 之后并 trim，替换全部 `${natives_directory}`；
    /// 非空且 != nativesDir 时返回，否则返回空串。
    pub(crate) fn parse_java_library_path(
        &self,
        options: &LaunchOptions,
        natives_dir: &str,
    ) -> Result<String, Error> {
        // 源：GetJVMParams(options)（jvm_args.rs 协同提供；异常向上传播 → ?）
        let jvms = self.get_jvm_params(options)?;
        for jvm in &jvms {
            // 源：Contains("java.library.path", OrdinalIgnoreCase)
            // ⚠️ 偏差：to_lowercase 为 Unicode 小写化，OrdinalIgnoreCase 为 ASCII 忽略大小写；
            // 参数均为 ASCII，实际等价（见日志 p34）
            if jvm.to_lowercase().contains("java.library.path") {
                if let Some(eq_idx) = jvm.find('=') {
                    let mut lib_path = jvm[eq_idx + 1..].trim().to_string();
                    lib_path = lib_path.replace("${natives_directory}", natives_dir);
                    // verbatim（\\?\ 前缀）路径下 '/' 不是分隔符而是普通字符，与模板
                    // 里的 '/java' 拼接后 CreateDirectory 报 ERROR_INVALID_NAME (123)；
                    // Windows 上 '/' 与 '\' 等价（verbatim 除外），统一换成 '\' 无害且必要。
                    if lib_path.starts_with(r"\\?\") {
                        lib_path = lib_path.replace('/', "\\");
                    }
                    if !lib_path.is_empty() && lib_path != natives_dir {
                        return Ok(lib_path);
                    }
                }
            }
        }
        Ok(String::new())
    }

    /// 收集适用于当前平台的 natives 库列表（源：`GetNatives`，private，递归处理继承）。
    /// 有 rules 时逐条 is_rule_suitable（单规则判定，非 IsRulesSuitable），无 rules 走 else
    /// 分支；命中且不重复则加入（⚠️ 偏差：C# List.Contains 为引用相等，Rust 为值相等，
    /// 去重更激进，见日志 p34）。继承版本递归后整体 check_libs_ver 去重取最新。
    pub(crate) fn get_natives(&self, options: &LaunchOptions) -> Vec<Library> {
        let game_dir = self.effective_game_dir(options);
        let mut lib_list: Vec<Library> = Vec::new();

        // 源：var locator = new DefaultVersionLocator(_gameDir);
        //      var meta = locator.GetVersionMetadata(options.Version);
        let locator = DefaultVersionLocator::new(game_dir, DownloadMirror::Official);
        if let Some(meta) = locator.get_version_metadata(&options.version) {
            // 源：if (meta?.Libraries is not null)（Rust 模型 libraries 为必填 Vec）
            for lib in &meta.libraries {
                if let Some(rules) = &lib.rules {
                    if !rules.is_empty() {
                        for rule in rules {
                            if is_rule_suitable(Some(rule)) && is_natives(lib) {
                                if !lib_list.contains(lib) {
                                    lib_list.push(lib.clone());
                                }
                            }
                        }
                    }
                } else if is_natives(lib) {
                    if !lib_list.contains(lib) {
                        lib_list.push(lib.clone());
                    }
                }
            }

            // 源：if (meta is not null && !string.IsNullOrEmpty(meta.InheritsFrom))
            //      LibList.AddRange(GetNatives(options with { Version = meta.InheritsFrom }));
            if let Some(inherits) = meta.inherits_from.as_deref().filter(|s| !s.is_empty()) {
                let inherited_options = LaunchOptions {
                    version: inherits.to_string(),
                    extra_libraries: None, // 同 get_class_path：只在根版本合并一次
                    remove_libraries: None, // 排除同样只在根版本做一次
                    ..options.clone()
                };
                lib_list.append(&mut self.get_natives(&inherited_options));
            }
        }

        // 启动器注入的额外库同样参与 natives 解压：先按 name 覆盖，再只保留 natives 角色
        // （先合并才能覆盖掉上游 natives 条目；覆盖项本身不是 natives 时按普通 classpath 库处理）
        if let Some(extra) = &options.extra_libraries {
            merge_libraries(&mut lib_list, extra);
        }
        if let Some(remove) = &options.remove_libraries {
            remove_libraries(&mut lib_list, remove);
        }
        lib_list.retain(|lib| is_natives(lib));

        check_libs_ver(lib_list)
    }

    // 注：parse_game_json_config（B8 重复版）已删除——版本 JSON 解析统一走 jvm_args.rs 的 parse_game_json
    // 原实现语义（源 ParseGameJson）：文件缺失/畸形 JSON 的错误映射见 jvm_args.rs 对应方法
}

// ── 源 private static / 辅助函数 ────────────────────────

/// 源 catch 块：写入 `logs/launch-errors.log`（尽力而为，失败静默）。
/// 记录格式 `[{UTC:O}] [LaunchExecutor] {ex}\n\n`；时间戳为秒级 UTC（近似，见 unix_to_utc_string）。
fn log_launch_error(err: &Error) {
    // 源：Directory.CreateDirectory(logDir) + File.AppendAllText（catch 内，失败静默）
    let log_dir = Path::new(&get_data_dir()).join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let log_file = log_dir.join("launch-errors.log");
    let mut file = match fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
    {
        Ok(f) => f,
        Err(_) => return,
    };
    let _ = writeln!(
        file,
        "[{}] [LaunchExecutor] {err}\n",
        unix_to_utc_string(SystemTime::now())
    );
}

/// 数据目录：由 `qomicex-platform` 统一提供（QOMICEX_HOME / 平台数据目录 /
/// `.qomicex-bootstrap` 重定向）。
fn get_data_dir() -> String {
    qomicex_platform::Platform::current()
        .map(|platform| platform.paths.data_dir().to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Unix 秒 → UTC 时间串（近似源 `DateTime.UtcNow.ToString("O")`；⚠️ 无 chrono 依赖
/// （B2 定案），秒级精度、无小数秒/时区偏移，格式 `YYYY-MM-DDTHH:MM:SSZ`，见日志 p34）。
/// 民用日期换算采用 Howard Hinnant civil_from_days 算法。
fn unix_to_utc_string(t: SystemTime) -> String {
    let dur = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = dur.as_secs() as i64;
    // 毫秒精度（源 {UTC:O} 为 7 位小数，日志场景毫秒足够；偏差记录见 p34）
    let millis = (dur.subsec_nanos() / 1_000_000) as u32;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (hour, minute, sec) = (rem / 3600, (rem % 3600) / 60, rem % 60);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{sec:02}.{millis:03}Z")
}

/// 列出目录下的子目录（完整路径，源 `Directory.GetDirectories`；IO 失败 → Err）
fn read_sub_dirs(dir: &Path) -> Result<Vec<String>, Error> {
    let mut dirs = Vec::new();
    for entry in fs::read_dir(dir).map_err(io_err)? {
        let entry = entry.map_err(io_err)?;
        if entry.path().is_dir() {
            dirs.push(entry.path().to_string_lossy().into_owned());
        }
    }
    Ok(dirs)
}

/// 取路径末段文件名（源 `Path.GetFileName`）
fn file_name(path: &str) -> &str {
    Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
}

/// 读取顶层字符串字段（源 STJ 语义：缺失/显式 null → null；类型不符 → JsonException）

/// 源 ParamsException("版本Json解析失败")（逐字消息）

/// 启动流程中的 IO 失败 → Error::Params（消息保留源失败结果模式 "启动失败,{ex.Message}"，
/// 见日志 p34 错误映射决策）
fn io_err(e: std::io::Error) -> Error {
    Error::Params {
        message: format!("启动失败,{e}"),
        source: Some(Box::new(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_timestamp_has_millis() {
        let s = unix_to_utc_string(std::time::SystemTime::now());
        // yyyy-MM-ddTHH:mm:ss.SSSZ 形态
        assert!(s.len() >= 24);
        assert!(s.ends_with('Z'));
        assert!(s.contains('.'));
    }

    /// 退出事件总线连通性：订阅后发送，接收方应按序收到事件
    /// （真实进程退出 → launch_inner 后台任务发布的链路由启动器集成场景覆盖）。
    #[tokio::test]
    async fn game_exit_event_bus_roundtrip() {
        let mut rx = subscribe_game_exit();
        game_exit_tx()
            .send(GameExitEvent { pid: 4321, code: 3 })
            .expect("send exit event");
        let ev = tokio::time::timeout(std::time::Duration::from_secs(1), rx.recv())
            .await
            .expect("timeout waiting for exit event")
            .expect("bus closed");
        assert_eq!(ev.pid, 4321);
        assert_eq!(ev.code, 3);
    }

    /// kill_blocking 对不存在的进程返回 false（Windows taskkill 非零退出码；
    /// Unix kill -0 探测失败）。
    #[test]
    fn kill_blocking_reports_missing_process() {
        use crate::api::launch::LaunchExecutor as _;
        let executor = LaunchExecutor::new("Qomicex".to_string(), String::new());
        assert!(!executor.kill_blocking(i32::MAX));
    }

    #[test]
    fn java_home_is_derived_from_bin_java() {
        use crate::util::platform::java_home_from_executable;
        #[cfg(windows)]
        {
            let home = java_home_from_executable(r"C:\Tools\jdk-21\bin\java.exe");
            assert_eq!(home, std::path::PathBuf::from(r"C:\Tools\jdk-21"));
        }
        #[cfg(unix)]
        {
            let home = java_home_from_executable("/usr/lib/jvm/java-21/bin/java");
            assert_eq!(home, std::path::PathBuf::from("/usr/lib/jvm/java-21"));
        }
        assert!(java_home_from_executable("java").as_os_str().is_empty());
    }

    #[test]
    fn log_gate_flushes_early_lines_after_pid() {
        let mut rx = subscribe_game_log();
        let gate = LogGate::default();
        gate.push(qomicex_platform::LogLine {
            stream: qomicex_platform::LogStream::Stdout,
            text: "early".to_string(),
        });
        gate.set_pid(987_653);

        let mut flushed = None;
        while let Ok(line) = rx.try_recv() {
            if line.pid == 987_653 {
                flushed = Some(line);
                break;
            }
        }
        let line = flushed.expect("early log flushed after pid");
        assert_eq!(line.text, "early");
        assert!(line.is_stdout);
    }

    #[test]
    fn log_gate_emits_lines_when_pid_is_zero() {
        let mut rx = subscribe_game_log();
        let gate = LogGate::default();
        gate.set_pid(0);
        gate.push(qomicex_platform::LogLine {
            stream: qomicex_platform::LogStream::Stderr,
            text: "zero-pid-after-ready".to_string(),
        });

        let mut found = None;
        while let Ok(line) = rx.try_recv() {
            if line.text == "zero-pid-after-ready" {
                found = Some(line);
                break;
            }
        }
        let line = found.expect("line after ready is emitted even with pid 0");
        assert_eq!(line.pid, 0);
        assert!(!line.is_stdout);
    }

    /// 额外库参与 natives 解压：只取 natives 角色（同名覆盖），普通库不进 natives 列表；
    /// 同名覆盖发生在角色筛选之前，非 natives 的覆盖项会把上游 natives 条目一并顶掉。
    #[test]
    fn get_natives_includes_extra_natives_only() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-extra-natives-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
                "releaseTime":"2023-06-12T00:00:00+00:00","time":"2023-06-12T00:00:00+00:00",
                "libraries":[
                {"name":"org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64","downloads":{"artifact":{"path":"org/lwjgl/lwjgl-stb/3.3.1/lwjgl-stb-3.3.1-natives-linux-arm64.jar","url":"https://example.invalid/b.jar","sha1":"","size":0}}},
                {"name":"org.lwjgl:lwjgl-platform:2.9.4","downloads":{"classifiers":{"natives-windows":{"path":"org/lwjgl/lwjgl-platform/2.9.4/lwjgl-platform-2.9.4-natives-windows.jar","url":"https://example.invalid/c.jar","sha1":"","size":0}}},"natives":{"windows":"natives-windows"}}
            ]}"#,
        )
        .unwrap();

        let lib = |name: &str| Library {
            name: name.to_string(),
            downloads: None,
            rules: None,
            natives: None,
            extract: None,
        };
        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = LaunchOptions {
            version: "1.20.1".to_string(),
            extra_libraries: Some(vec![
                lib("org.lwjgl:lwjgl:3.3.1"),
                lib("org.lwjgl:lwjgl-platform:2.9.4"),
                lib("org.lwjgl:lwjgl-stb:3.3.1:natives-freebsd-arm64"),
            ]),
            ..Default::default()
        };

        let names: Vec<String> = executor
            .get_natives(&options)
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(
            names,
            [
                "org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64",
                "org.lwjgl:lwjgl-stb:3.3.1:natives-freebsd-arm64",
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 指定排除的坐标不再参与 natives 解压。
    #[test]
    fn remove_libraries_drops_matching_natives() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-remove-natives-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
                "releaseTime":"2023-06-12T00:00:00+00:00","time":"2023-06-12T00:00:00+00:00",
                "libraries":[
                {"name":"org.lwjgl:lwjgl-platform:2.9.4","downloads":{"classifiers":{"natives-windows":{"path":"org/lwjgl/lwjgl-platform/2.9.4/lwjgl-platform-2.9.4-natives-windows.jar","url":"https://example.invalid/c.jar","sha1":"","size":0}}},"natives":{"windows":"natives-windows"}},
                {"name":"org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64","downloads":{"artifact":{"path":"org/lwjgl/lwjgl-stb/3.3.1/lwjgl-stb-3.3.1-natives-linux-arm64.jar","url":"https://example.invalid/b.jar","sha1":"","size":0}}}
            ]}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = LaunchOptions {
            version: "1.20.1".to_string(),
            remove_libraries: Some(vec!["org.lwjgl:lwjgl-platform".to_string()]),
            ..Default::default()
        };

        let names: Vec<String> = executor
            .get_natives(&options)
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(
            names,
            ["org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64"],
            "被排除的 natives 条目不应参与解压"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
