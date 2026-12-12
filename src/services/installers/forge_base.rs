// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Forge 安装器共享基类（B9）
//!
//! 对应源文件：Qomicex.Core.AOT/Services/Installers/ForgeInstallerBase.cs（303 行）
//!
//! 设计决策（详见 b9-logs/p38-forge-base.md）：
//! - `internal abstract class ForgeInstallerBase : InstallerBase` → `pub(crate) struct ForgeInstallerBase`：
//!   实例字段承载状态（源 ForgeInstaller 构造器直接赋值这些 internal 字段，字段全部 pub(crate)）；
//!   "抽象基类"语义不模拟（无虚方法）；Legacy/New 安装分支（源 InstallLegacyForge/InstallForge）
//!   属调用方 forge/install.rs（源 ForgeInstaller.cs，P39 范围），本文件仅承载共享逻辑；
//! - 源实例方法未使用实例状态 → 移植为关联函数（沿用 installer.rs 先例：
//!   `RunInstallProcess` 实例方法 → 静态，见 P35 日志）；
//! - JsonObject/JsonNode → `serde_json::Map<String, Value>` / `Value`；
//! - 源通用 `Exception` → `Error::Params`（校验/数据类错误；下载错误传播
//!   `InstallerBase::download_file_async` 的 `Error::DownloadFailed`，同 fabric/install.rs 错误语义定案）；
//! - InstallerBase 静态工具复用：maven_to_path / download_file_async / get_jar_main_class /
//!   run_install_process / create_http_client；SHA1 计算复用 checksum::sha1_hex（源
//!   `BitConverter.ToString(hash).Replace("-","").ToLower()` 语义）。
//!
//! ⚠️ 任务描述提及的 `ForgeLegacy` 枚举在源中不存在（ForgeInstallerBase.cs 与 ForgeInstaller.cs
//! 均无枚举定义；Legacy/New 判定为 `IsLegacyForgeInstaller` → bool，属 P39 范围），
//! 按"按源"原则未发明枚举。

use std::collections::HashMap;
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;
use serde_json::{Map, Value};

use crate::error::Error;
use crate::net::NetworkConfig;
use crate::services::download::checksum::sha1_hex;
use crate::services::installers::installer::InstallerBase;
use crate::services::launch::process::run_jvm_blocking;
use crate::util::command_line::split_command_line;
use crate::util::platform::{get_separator, java_home_from_executable};

/// 源 URL 替换映射条目（源：`internal struct SourcesList { Original; Default; }`）。
pub(crate) struct SourcesList {
    /// 原始地址（源：`Original`）
    pub original: String,
    /// 替换后的默认地址（源：`Default`）
    pub default: String,
}

/// Forge 安装器共享基类（源：`internal abstract class ForgeInstallerBase : InstallerBase`）。
///
/// "抽象"语义由调用方（forge/install.rs）决定；本结构体承载 Forge 安装器共有的
/// 实例状态与共享逻辑（URL 解析、processor 执行、Maven 坐标/路径解析、参数替换等）。
pub(crate) struct ForgeInstallerBase {
    /// 下载源基地址（源：`BaseUrl`，可能含 `|` 分隔的多地址）
    pub base_url: String,
    /// 下载源编号（源：`SourceId`，0=官方，1=BMCLAPI 镜像）
    pub source_id: i32,
    /// Minecraft 根目录（源：`gameDir`）
    pub game_dir: String,
    /// 游戏版本（源：`gameVersion`）
    pub game_version: String,
    /// Forge 安装器文件路径（源：`_installerPath`）
    pub installer_path: String,
    /// 主版本 jar 路径（源：`_mainJarPath`）
    pub main_jar_path: String,
    /// 源 URL 替换映射列表（源：`SourceMappings`）
    pub source_mappings: Vec<SourcesList>,
}

impl ForgeInstallerBase {
    /// 按 SourceMappings 替换下载源 URL（源：`ResolveUrl(string originalUrl)`）。
    ///
    /// 命中首个 `Original == originalUrl` 的映射返回其 `Default`，否则原样返回
    /// （对应 `FirstOrDefault(...)` 后 `mapping.Default ?? originalUrl`）。
    pub(crate) fn resolve_url(&self, original_url: &str) -> String {
        self.source_mappings
            .iter()
            .find(|m| m.original == original_url)
            .map(|m| m.default.clone())
            .unwrap_or_else(|| original_url.to_string())
    }

    /// 执行单个 Forge processor（源：`RunProcessor(JsonObject ipObj, JsonObject processor,
    /// string versionId, string gameDir, string javaPath)`，async）。
    ///
    /// 逻辑要点（逐字保留源）：
    /// 1. 源 `if (processor == null) return;`：Rust `&Map` 不可能为空，省略（见日志 U2）；
    /// 2. 先经 `ReplaceOutputs` 生成输出表：任一输出文件已存在且 SHA1 匹配 → 提前成功返回
    ///    （处理器幂等判定，跳过执行）；
    /// 3. `processor.jar`（Maven 坐标）解析本地库路径，缺失则按
    ///    `{BaseUrl}/{group→/}/{artifact}/{version}/{artifact}-{version}.jar` 下载
    ///    （每次新建 HttpClient，同源 `DownloadFileAsync(CreateHttpClient(), ...)`）；
    /// 4. `classpath` 数组逐项同规则下载并拼接 classpath 串（分隔符：Windows `;`，其余 `:`；
    ///    尾部 `;`/`:` 去除，对应 `TrimEnd(';', ':')`）；
    /// 5. `args` 数组空格拼接（`TrimEnd(' ')`）→ `ReplaceArguments` 占位符/内联坐标替换；
    /// 6. `GetJarMainClass` 取 jar 的 Main-Class（空 → 报错）→
    ///    `RunInstallProcess("-cp \"{cps}{sep}{jar}\" {main} {args}", javaPath)`；
    /// 7. 退出码非 0 → 报错（含命令与退出码）；执行后重新校验输出文件存在 + SHA1 匹配。
    ///
    /// ⚠️ UNMAPPED U1：源 `string processorJar = processor["jar"]?.ToString() ?? "未知Jar";`
    /// 赋值后从未使用（dead code）→ 省略。
    /// ⚠️ `versionId` 参数源方法体内未使用，保留以对齐源签名（`_version_id`）。
    /// 错误映射：校验类 → `Error::Params`；下载失败 → 传播 `Error::DownloadFailed`。
    pub(crate) async fn run_processor(
        &self,
        ip_obj: &Map<String, Value>,
        processor: &Map<String, Value>,
        _version_id: &str,
        game_dir: &str,
        java_path: &str,
    ) -> Result<(), Error> {
        // 源：`string separator = OperatingSystem.IsWindows() ? ";" : ":";`
        let separator = if cfg!(target_os = "windows") {
            ";"
        } else {
            ":"
        };

        // 源：输出文件已存在且 SHA1 匹配 → 处理器已执行过，提前返回
        let output_paths = self.replace_outputs(ip_obj, processor, game_dir)?;
        for (key, value) in &output_paths {
            let file_path = self.resolve_processor_output_path(key)?;
            let file_sha1 = value.trim_matches('\'');
            if Path::new(&file_path).is_file() && Self::verify_file_sha1(&file_path, file_sha1) {
                return Ok(());
            }
        }

        // 源：`var jar = processor["jar"]?.ToString(); if (string.IsNullOrEmpty(jar)) throw ...`
        let jar = processor.get("jar").map(node_to_string).unwrap_or_default();
        if jar.is_empty() {
            return Err(Error::Params {
                message: "Processor Jar路径未定义".to_string(),
                source: None,
            });
        }
        // 源：`var jarParts = jar.Split(':'); if (jarParts.Length < 3) throw ...`
        let jar_parts: Vec<&str> = jar.split(':').collect();
        if jar_parts.len() < 3 {
            return Err(Error::Params {
                message: format!("Processor Jar格式错误: {jar}"),
                source: None,
            });
        }

        // 缺失时下载：URL 复用 `maven_to_path`（正确剥离 `@type`、拼接 classifier），
        // 前缀 base_url；base_url 含 `|` 多源时逐源 HEAD 探测首个可达者。
        let jar_path = Self::resolve_library_path(game_dir, &jar)?;
        if !Path::new(&jar_path).is_file() {
            let download_url = Self::resolve_download_url(&self.base_url, &jar).await;
            let client = InstallerBase::create_http_client();
            InstallerBase::download_file_async(&client, &download_url, &jar_path, 5).await?;
        }

        // 源：classpath 数组逐项解析/下载并拼接（尾部分隔符去除）
        let mut cps = String::new();
        if let Some(classpath_arr) = processor.get("classpath").and_then(|v| v.as_array()) {
            for cp in classpath_arr {
                let cp_str = node_to_string(cp);
                let cp_parts: Vec<&str> = cp_str.split(':').collect();
                if cp_parts.len() < 3 {
                    return Err(Error::Params {
                        message: format!("Classpath格式错误: {cp_str}"),
                        source: None,
                    });
                }
                let cp_jar_path = Self::resolve_library_path(game_dir, &cp_str)?;
                if !Path::new(&cp_jar_path).is_file() {
                    let download_url = Self::resolve_download_url(&self.base_url, &cp_str).await;
                    let client = InstallerBase::create_http_client();
                    InstallerBase::download_file_async(&client, &download_url, &cp_jar_path, 5)
                        .await?;
                }
                cps.push_str(&cp_jar_path);
                cps.push_str(separator);
            }
            // 源：`cps = cps.TrimEnd(';', ':');`
            cps = cps.trim_end_matches([';', ':']).to_string();
        }

        let args = self.build_processor_args(ip_obj, processor)?;

        // 源：`var mainClass = GetJarMainClass(jarPath); if (string.IsNullOrEmpty(mainClass)) throw ...`
        let main_class = InstallerBase::get_jar_main_class(&jar_path)?;
        if main_class.is_empty() {
            return Err(Error::Params {
                message: format!("无法获取Jar主类: {jar_path}"),
                source: None,
            });
        }

        // 源：`string command = $"-cp \"{cps}{separator}{jarPath}\" {mainClass} {args}";`
        let separator = get_separator();
        let command_display = format!("-cp {cps}{separator}{jar_path} {main_class} {args}");
        let classpath = processor_classpath(&cps, &jar_path);
        let exit_code = run_jvm_blocking(qomicex_platform::JvmLaunchPlan {
            java_home: java_home_from_executable(java_path),
            target: qomicex_platform::LaunchTarget::MainClass {
                main_class: main_class.clone(),
                classpath,
                program_args: split_command_line(&args),
            },
            jvm_args: Vec::new(),
            env: Vec::new(),
            cwd: None,
            renderer_library: None,
        })
        .map(|exit| exit.code)
        .unwrap_or(-1);
        if exit_code != 0 {
            return Err(Error::Params {
                message: format!(
                    "Processor执行失败，命令: {java_path} {command_display}\nExit code:{exit_code}"
                ),
                source: None,
            });
        }

        // 源：执行后重新校验输出文件存在 + SHA1 匹配
        let output_paths = self.replace_outputs(ip_obj, processor, game_dir)?;
        for (key, value) in &output_paths {
            let file_path = self.resolve_processor_output_path(key)?;
            let file_sha1 = value.trim_matches('\'');
            if !Path::new(&file_path).is_file() {
                return Err(Error::Params {
                    message: format!("Processor执行失败: 输出文件不存在 - {file_path}"),
                    source: None,
                });
            }
            if !Self::verify_file_sha1(&file_path, file_sha1) {
                return Err(Error::Params {
                    message: format!("输出文件SHA1不匹配: {file_path}"),
                    source: None,
                });
            }
        }
        Ok(())
    }

    /// 校验文件 SHA1（源：`internal static bool VerifyFileSha1(string filePath,
    /// string expectedHash)`）。
    ///
    /// 文件不存在 → false（源先判 `File.Exists`）；实际哈希为小写十六进制
    /// （源 `BitConverter.ToString(hash).Replace("-", "").ToLower()`，复用 checksum::sha1_hex），
    /// 与期望值两侧 Trim 后忽略大小写比较（源 `OrdinalIgnoreCase`）。
    /// ⚠️ UNMAPPED U6：源 `File.OpenRead` 失败抛异常；此处遵循 fabric::install::verify_file_sha1
    /// 先例，IO 失败记日志并返回 false（调用方均先经 File.Exists 前置检查，实际不可达）。
    pub(crate) fn verify_file_sha1(file_path: &str, expected_hash: &str) -> bool {
        if !Path::new(file_path).is_file() {
            return false;
        }
        let bytes = match std::fs::read(file_path) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("SHA1 校验读取文件失败：{e}");
                return false;
            }
        };
        sha1_hex(&bytes)
            .trim()
            .eq_ignore_ascii_case(expected_hash.trim())
    }

    /// HEAD 探测 URL 是否可用（源：`internal static async Task<bool>
    /// IsFileUrlAvailableAsync(string url, int timeoutSeconds = 10)`）。
    ///
    /// - 基础校验：URL 非空白且为绝对 URI（源 `Uri.IsWellFormedUriString(url, UriKind.Absolute)`）
    ///   ⚠️ UNMAPPED U3：以 `reqwest::Url::parse` 成功 + http/https scheme 检查近似；
    /// - 独立 HttpClient 并设置请求超时（源 `client.Timeout = TimeSpan.FromSeconds(...)`）；
    /// - HEAD 请求返回 2xx → true；任何异常（网络/超时/非 2xx 非异常情形）→ false
    ///   （源 catch 全部异常 → false；`IsSuccessStatusCode` 仅 2xx）。
    /// - ⚠️ UNMAPPED U10：源默认参数 `timeoutSeconds = 10` → Rust 显式传参，调用方传 10。
    pub(crate) async fn is_file_url_available_async(url: &str, timeout_seconds: u64) -> bool {
        if url.trim().is_empty() {
            return false;
        }
        let Ok(parsed) = reqwest::Url::parse(url) else {
            return false;
        };
        if !(parsed.scheme() == "http" || parsed.scheme() == "https") {
            return false;
        }
        let builder = NetworkConfig::global()
            .apply(reqwest::Client::builder().timeout(Duration::from_secs(timeout_seconds)));
        let Ok(client) = builder.build() else {
            return false;
        };
        let Ok(response) = client.head(url).send().await else {
            return false;
        };
        response.status().is_success()
    }

    /// Maven 坐标解析为本地库路径（源：`internal string ResolveLibraryPath(string gameDir,
    /// string mavenCoordinate)`）。
    ///
    /// `MavenToPath`（复用 InstallerBase::maven_to_path）结果为空 → 报错（源 throw
    /// `无效的Maven坐标`）；`/` 替换为平台目录分隔符（源
    /// `relativePath.Replace('/', Path.DirectorySeparatorChar)`）后拼
    /// `{gameDir}/libraries/{path}`（源 `Path.Combine(gameDir, "libraries", ...)`）。
    /// 源为实例方法但未用实例状态 → 移植为关联函数。
    pub(crate) fn resolve_library_path(
        game_dir: &str,
        maven_coordinate: &str,
    ) -> Result<String, Error> {
        let relative_path = InstallerBase::maven_to_path(maven_coordinate);
        if relative_path.trim().is_empty() {
            return Err(Error::Params {
                message: format!("无效的Maven坐标: {maven_coordinate}"),
                source: None,
            });
        }
        let normalized_relative_path =
            relative_path.replace('/', &std::path::MAIN_SEPARATOR.to_string());
        Ok(join_path(
            &join_path(game_dir, "libraries"),
            &normalized_relative_path,
        ))
    }

    /// 由 Maven 坐标构造下载 URL：`{base_url}/{maven_to_path(coord)}`。
    ///
    /// 复用 `maven_to_path` 而非手工拼 `group/artifact/version/artifact-version.jar`，
    /// 以保证与本地路径完全一致（正确剥离 `@type` 后缀、拼接 classifier）。
    /// 手工拼接会把 `org.ow2.asm:asm-commons:9.3@jar` 拼成
    /// `…/9.3@jar/asm-commons-9.3@jar.jar`（错误 URL）。
    ///
    /// `base_url` 可能含 `|` 分隔的多备选源（Forge/NeoForge 官方源）；此时逐源拼接
    /// `{base}/{path}` 并 HEAD 探测，取首个可达者；全部不可达时保留最后拼接结果
    /// （与 get_miss_*_libraries 的多源语义一致）。
    pub(crate) async fn resolve_download_url(base_url: &str, maven_coordinate: &str) -> String {
        let path = InstallerBase::maven_to_path(maven_coordinate);
        if base_url.contains('|') {
            let mut url = format!("{base_url}/{path}");
            for base in base_url.split('|') {
                url = format!("{base}/{path}");
                if Self::is_file_url_available_async(&url, 10).await {
                    break;
                }
            }
            url
        } else {
            format!("{base_url}/{path}")
        }
    }
    /// 解析 processor 输出键为本地文件路径（源：`internal string
    /// ResolveProcessorOutputPath(string outputKey)`）。
    ///
    /// - 空 → 空字符串（源直接返回 string.Empty）；
    /// - 绝对路径（源 `Path.IsPathRooted` → Rust `Path::has_root()`）：前缀必须与 gameDir
    ///   忽略大小写一致（源 `StartsWith(this.gameDir, OrdinalIgnoreCase)`），否则报错
    ///   `Forge处理器输出路径越界`（⚠️ UNMAPPED U7：`eq_ignore_ascii_case` 近似 OrdinalIgnoreCase）；
    /// - 相对形态：剥除两端 `[`/`]`（源 `TrimEnd(']').TrimStart('[')`）后按 Maven 坐标解析，
    ///   无效坐标原样返回；否则拼 `{gameDir}/libraries/{path}`。
    pub(crate) fn resolve_processor_output_path(&self, output_key: &str) -> Result<String, Error> {
        if output_key.is_empty() {
            return Ok(String::new());
        }
        if Path::new(output_key).has_root() {
            if !output_key
                .get(..self.game_dir.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&self.game_dir))
            {
                return Err(Error::Params {
                    message: format!("Forge处理器输出路径越界: {output_key}"),
                    source: None,
                });
            }
            return Ok(output_key.to_string());
        }
        let raw_key = output_key.trim_end_matches(']').trim_start_matches('[');
        let lib_maven_path = InstallerBase::maven_to_path(raw_key);
        if lib_maven_path.is_empty() {
            return Ok(output_key.to_string());
        }
        let lib_maven_path = lib_maven_path.replace('/', &std::path::MAIN_SEPARATOR.to_string());
        Ok(join_path(
            &join_path(&self.game_dir, "libraries"),
            &lib_maven_path,
        ))
    }

    /// 生成 processor 输出映射（源：`internal Dictionary<string, string> ReplaceOutputs(
    /// JsonObject ipObj, JsonObject processor, string gameDir)`）。
    ///
    /// `processor.outputs` 缺失 → 空表；每项 `{key}={value}` 先经 `ReplaceArguments`
    /// 整体替换，再 `Split('=')`——恰好 2 段才收录（其余丢弃，源 `if (splitArr.Length != 2)
    /// continue;`）。Rust `str::split` 保留空段，与 C# 默认 Split 行为一致（如 `=x` 收录空键）。
    /// ⚠️ 源 `outputs` 非对象时 `AsObject()` 抛 InvalidOperationException → Rust
    /// `as_object()` None 跳过（UNMAPPED U5，防御性收敛）。
    /// ⚠️ `gameDir` 参数源方法体内未使用，保留以对齐源签名（`_game_dir`）。
    pub(crate) fn replace_outputs(
        &self,
        ip_obj: &Map<String, Value>,
        processor: &Map<String, Value>,
        _game_dir: &str,
    ) -> Result<HashMap<String, String>, Error> {
        let mut outputs = HashMap::new();
        let Some(outputs_obj) = processor.get("outputs").and_then(|v| v.as_object()) else {
            return Ok(outputs);
        };
        for (key, value) in outputs_obj {
            let replaced_str =
                self.replace_arguments(ip_obj, &format!("{key}={}", node_to_string(value)))?;
            let split_arr: Vec<&str> = replaced_str.split('=').collect();
            if split_arr.len() != 2 {
                continue;
            }
            outputs.insert(split_arr[0].to_string(), split_arr[1].to_string());
        }
        Ok(outputs)
    }

    /// 替换参数中的占位符（源：`internal string ReplaceArguments(JsonObject ipObj,
    /// string args)`）。
    ///
    /// 依次执行三类替换：
    /// 1. `ipObj.data` 各属性：取其 `client` 值（非空时）替换 `{属性名}` 占位符，
    ///    值先经 `NormalizeProcessorValue`（`[maven]` → 本地库路径，`'` 剥离）；
    /// 2. 固定占位符：`{MINECRAFT_VERSION}` → gameVersion；`{MINECRAFT_JAR}` → mainJarPath
    ///    （绝对路径原样，否则 `Path.Combine(gameDir, ...)`）；`{ROOT}` → gameDir；
    ///    `{LIBRARY_DIR}` → `{gameDir}/libraries`（源字面量使用 `/`，保留）；`{INSTALLER}` →
    ///    installerPath；`{SIDE}` → "client"；
    /// 3. `ReplaceInlineMavenCoordinates` 替换 `[...]` 内联坐标。
    ///
    /// `Contains` 判断后替换（源两处均先判断再 Replace，全量替换语义同 `str::replace`）。
    /// ⚠️ 源 `prop.Value?["client"]` 对非对象抛 InvalidOperationException → Rust `.get()`
    /// 返回 None 跳过（UNMAPPED U4）。
    pub(crate) fn replace_arguments(
        &self,
        ip_obj: &Map<String, Value>,
        args: &str,
    ) -> Result<String, Error> {
        let mut args = args.to_string();
        if let Some(data_obj) = ip_obj.get("data").and_then(|v| v.as_object()) {
            for (name, value) in data_obj {
                if let Some(client_value) = value.get("client") {
                    let value_str = node_to_string(client_value);
                    if !value_str.is_empty() {
                        let placeholder = format!("{{{name}}}");
                        if args.contains(&placeholder) {
                            let replacement = self.normalize_processor_value(&value_str)?;
                            args = args.replace(&placeholder, &replacement);
                        }
                    }
                }
            }
        }

        // 源：固定占位符替换字典（保持字典序执行无依赖）
        let minecraft_jar = if Path::new(&self.main_jar_path).has_root() {
            self.main_jar_path.clone()
        } else {
            join_path(&self.game_dir, &self.main_jar_path)
        };
        let replacements = [
            ("{MINECRAFT_VERSION}", self.game_version.clone()),
            ("{MINECRAFT_JAR}", minecraft_jar),
            ("{ROOT}", self.game_dir.clone()),
            ("{LIBRARY_DIR}", format!("{}/libraries", self.game_dir)),
            ("{INSTALLER}", self.installer_path.clone()),
            ("{SIDE}", "client".to_string()),
        ];
        for (key, value) in replacements {
            if args.contains(key) {
                args = args.replace(key, &value);
            }
        }

        args = self.replace_inline_maven_coordinates(&args)?;
        Ok(args)
    }

    /// 构建 processor 的 args 字符串（源：`run_processor` 内 args 构建逻辑）。
    ///
    /// 逐项替换占位符 → 含空格的参数加引号 → 空格拼接。修复了原逻辑中
    /// `ReplaceArguments` 在 quoting 之后执行导致带空格路径未被引用的问题。
    pub(crate) fn build_processor_args(
        &self,
        ip_obj: &Map<String, Value>,
        processor: &Map<String, Value>,
    ) -> Result<String, Error> {
        let mut args = String::new();
        if let Some(args_arr) = processor.get("args").and_then(|v| v.as_array()) {
            for arg in args_arr {
                let mut raw = node_to_string(arg);
                raw = self.replace_arguments(ip_obj, &raw)?;
                let process_arg = if raw.contains(' ') {
                    format!("\"{}\"", raw)
                } else {
                    raw
                };

                args.push_str(&process_arg);
                args.push(' ');
            }
            args = args.trim_end_matches(' ').to_string();
        }
        Ok(args)
    }

    /// 规范化 processor 数据值（源：`internal string NormalizeProcessorValue(string value)`）。
    ///
    /// 空白 → 原样返回；`[maven坐标]` 形态（首尾方括号）→ `ResolveLibraryPath(gameDir, 坐标)`
    /// （源 `value[1..^1]` 剥首尾；坐标非法 → 报错传播）；其余 → 剥离全部首尾单引号
    /// （源 `value.Trim('\'')`）。
    pub(crate) fn normalize_processor_value(&self, value: &str) -> Result<String, Error> {
        if value.trim().is_empty() {
            return Ok(value.to_string());
        }
        if value.starts_with('[') && value.ends_with(']') {
            let maven_coordinate = &value[1..value.len() - 1];
            return Self::resolve_library_path(&self.game_dir, maven_coordinate);
        }
        Ok(value.trim_matches('\'').to_string())
    }

    /// 替换字符串中的内联 Maven 坐标（源：`internal string
    /// ReplaceInlineMavenCoordinates(string value)`）。
    ///
    /// 正则 `\[(.+?)\]`（源 `"\\[(.+?)\\]"`，非贪婪）匹配全部内联坐标，逐个替换为
    /// `ResolveLibraryPath(gameDir, 组1)` 结果（源 `Replace(match.Value, replacement, Ordinal)`
    /// 全局替换，Rust `str::replace` 同语义；遍历基于原始 value 的匹配集，替换作用于 result，
    /// 与源一致——替换结果中新增的 `[...]` 不会被再次匹配）。
    ///
    /// ⚠️ 偏离源（修复）：仅替换**形如 Maven 坐标**（`:` 分段 ≥3 且无空段）的方括号片段。
    /// 替换发生在占位符展开之后，版本目录名等路径片段会含方括号（整合包名如
    /// `Better MC [NEOFORGE] BMC5` 注入 `{MINECRAFT_JAR}`/`{BINPATCH}` 路径），源无条件
    /// 把任意 `[...]` 当坐标 → `无效的Maven坐标: NEOFORGE` → 安装失败。此处对非坐标片段
    /// 原样保留（不解析、不报错）。
    pub(crate) fn replace_inline_maven_coordinates(&self, value: &str) -> Result<String, Error> {
        if value.trim().is_empty() {
            return Ok(value.to_string());
        }
        let mut result = value.to_string();
        let bracket_re = bracket_regex();
        for capture in bracket_re.captures_iter(value) {
            let coordinate = capture.get(1).map(|g| g.as_str()).unwrap_or_default();
            // 结构校验（≥3 段且无空段）近似 maven_to_path 的合法性判定；不调用
            // maven_to_path 以避免对路径方括号（非坐标）打印误导性的「无效的Maven坐标」日志。
            if coordinate.split(':').count() < 3
                || coordinate.split(':').any(|p| p.trim().is_empty())
            {
                continue;
            }
            let replacement = Self::resolve_library_path(&self.game_dir, coordinate)?;
            let matched = capture.get(0).map(|g| g.as_str()).unwrap_or_default();
            result = result.replace(matched, &replacement);
        }
        Ok(result)
    }

    /// 收集 processors 中 args 的内联 Maven 坐标（源：`internal List<string>
    /// ExtractMavenCoordinatesFromProcessors(JsonObject installProfileJson)`）。
    ///
    /// `processors` 数组逐项（仅 JsonObject，其余跳过，源 `OfType<JsonObject>()`）；
    /// 每项 `args` 数组逐元素正则 `\[(.+?)\]` 提取组 1。源为实例方法但未用实例状态 →
    /// 移植为关联函数。
    pub(crate) fn extract_maven_coordinates_from_processors(
        install_profile_json: &Map<String, Value>,
    ) -> Vec<String> {
        let mut coordinates = Vec::new();
        let Some(processors) = install_profile_json
            .get("processors")
            .and_then(|v| v.as_array())
        else {
            return coordinates;
        };
        let bracket_re = bracket_regex();
        for processor in processors.iter().filter_map(|p| p.as_object()) {
            let Some(args) = processor.get("args").and_then(|v| v.as_array()) else {
                continue;
            };
            for arg in args {
                let text = node_to_string(arg);
                if text.trim().is_empty() {
                    continue;
                }
                for capture in bracket_re.captures_iter(&text) {
                    if let Some(group) = capture.get(1) {
                        coordinates.push(group.as_str().to_string());
                    }
                }
            }
        }
        coordinates
    }

    /// 判断 processor 是否适用于指定 side（源：`internal bool ShouldRunProcessor(
    /// JsonObject processor, string side)`）。
    ///
    /// `sides` 缺失或为空数组 → true（源 `sides == null || sides.Count == 0`）；否则
    /// 任一元素与 side 忽略大小写相等（源 `string.Equals(v, side, OrdinalIgnoreCase)`）→ true。
    /// 源为实例方法但未用实例状态 → 移植为关联函数。
    pub(crate) fn should_run_processor(processor: &Map<String, Value>, side: &str) -> bool {
        let Some(sides) = processor.get("sides").and_then(|v| v.as_array()) else {
            return true;
        };
        if sides.is_empty() {
            return true;
        }
        sides
            .iter()
            .any(|t| node_to_string(t).eq_ignore_ascii_case(side))
    }
}

/// 内联 Maven 坐标正则 `\[(.+?)\]`（源 `Regex.Matches(value, "\\[(.+?)\\]")`）。
fn bracket_regex() -> &'static Regex {
    static BRACKET_RE: OnceLock<Regex> = OnceLock::new();
    BRACKET_RE.get_or_init(|| Regex::new(r"\[(.+?)\]").expect("静态正则编译失败"))
}

/// 模拟 C# `JsonNode.ToString()`：`JsonValue(string).ToString()` 返回不带引号的原始字符串，
/// 其余节点（数字/布尔/对象/数组）返回其 JSON 序列化文本；JSON null 节点映射为空字符串
/// （对应源 `?.ToString()` 的可空传播语义——null 节点各处均被 `IsNullOrEmpty` 跳过）。
fn node_to_string(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 模拟 C# `Path.Combine(a, b)` 的文件系统拼接（等效 `PathBuf::join`）。
///
/// 源使用 Path.Combine 处均为本地文件路径（非 URL），join 语义一致；返回 String
/// （本代码库路径一律 String，同 fabric/install.rs 约定）。
fn join_path(a: &str, b: &str) -> String {
    Path::new(a).join(b).to_string_lossy().to_string()
}

/// 版本隔离的主 jar 相对路径：`versions/{version_dir_name}/{version_dir_name}.jar`。
///
/// Forge/NeoForge processor 的 `{MINECRAFT_JAR}` 占位符必须指向**版本隔离目录**
/// （`version_dir_name`，如 `1.21.11-NeoForge-21.11.45`），与启动器 launch
/// （`services/launch/jvm_args.rs` 用 `options.version`＝版本目录名）及 AGENTS.md 路径系统
/// 一致。不能回落到共享的 `versions/{gameVersion}/{gameVersion}.jar`，否则会在
/// `versions/{gameVersion}/` 下产生一个"孤儿" vanilla 目录（只有 jar + json），
/// 实例列表里会多出一个损坏的原版实例。
pub(crate) fn main_jar_relative_path(version_dir_name: &str) -> String {
    format!("versions/{version_dir_name}/{version_dir_name}.jar")
}

/// 处理器 classpath：`cps` 已是 `;`/`:` 分隔的字符串，末尾追加 installer jar。
fn processor_classpath(cps: &str, jar_path: &str) -> Vec<std::path::PathBuf> {
    let separator = get_separator();
    let mut classpath: Vec<std::path::PathBuf> = cps
        .split(separator)
        .filter(|part| !part.is_empty())
        .map(std::path::PathBuf::from)
        .collect();
    classpath.push(std::path::PathBuf::from(jar_path));
    classpath
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::installers::installer::InstallerBase;
    use crate::util::command_line::split_command_line;

    #[test]
    fn processor_classpath_appends_installer_jar() {
        let separator = get_separator();
        let cps = format!("a{separator}b{separator}{separator}");
        let paths = processor_classpath(&cps, "/installer.jar");
        assert_eq!(
            paths,
            vec![
                std::path::PathBuf::from("a"),
                std::path::PathBuf::from("b"),
                std::path::PathBuf::from("/installer.jar"),
            ]
        );
    }

    fn base_with(game_dir: &str) -> ForgeInstallerBase {
        ForgeInstallerBase {
            base_url: "https://maven.minecraftforge.net".to_string(),
            source_id: 0,
            game_dir: game_dir.to_string(),
            game_version: "26.2".to_string(),
            installer_path: "C:/tmp/forge-26.2-65.1.1-installer.jar".to_string(),
            main_jar_path: "versions/26.2/26.2.jar".to_string(),
            source_mappings: Vec::new(),
        }
    }

    /// install_profile.json 的 data 段（对齐 Forge 1.21.x / 26.2-65.1.1）
    fn install_profile_with_data() -> serde_json::Value {
        serde_json::json!({
            "path": "net.minecraftforge:forge:26.2-65.1.1:shim",
            "data": {
                "PATCHED": { "client": "[net.minecraftforge:forge:26.2-65.1.1:client]" },
                "PATCHED_SHA": { "client": "'f9ef709fa7988febfca4c91b87d3d1ad8a438097'" },
                "MC_UNPACKED": { "client": "[net.minecraft:client:26.2]" },
                "MINECRAFT_JAR": { "client": null }
            }
        })
    }

    #[test]
    fn main_jar_relative_path_is_version_isolated_not_vanilla_shared() {
        // 回归：`{MINECRAFT_JAR}` 处理器占位符必须指向版本隔离目录 `version_dir_name`，
        // 而不能回落到共享 vanilla 目录 `versions/{gameVersion}/`，否则会产生"孤儿"
        // vanilla 目录、实例列表多出一个损坏的原版实例（社区反馈的现象）。
        let p = main_jar_relative_path("1.21.11-NeoForge-21.11.45");
        assert_eq!(
            p,
            "versions/1.21.11-NeoForge-21.11.45/1.21.11-NeoForge-21.11.45.jar"
        );
        assert!(
            !p.starts_with("versions/1.21.11/"),
            "不应回落到共享 vanilla 目录: {p}"
        );
    }

    /// 回归：processor jar/classpath 的下载 URL 必须复用 `maven_to_path`，
    /// 正确剥离 `@type` 后缀。旧实现手工拼 `{v}/{a}-{v}.jar`，会把
    /// `org.ow2.asm:asm-commons:9.3@jar` 拼成 `…/9.3@jar/asm-commons-9.3@jar.jar`（404）。
    #[tokio::test]
    async fn resolve_download_url_strips_at_suffix() {
        let base = "https://maven.neoforged.net/releases";
        let url =
            ForgeInstallerBase::resolve_download_url(base, "org.ow2.asm:asm-commons:9.3@jar").await;
        assert_eq!(
            url,
            "https://maven.neoforged.net/releases/org/ow2/asm/asm-commons/9.3/asm-commons-9.3.jar"
        );
        assert!(!url.contains("@jar"), "URL 不应残留 @jar: {url}");

        // 无 @ 的普通坐标
        let url2 =
            ForgeInstallerBase::resolve_download_url(base, "net.md-5:SpecialSource:1.11.0").await;
        assert_eq!(
            url2,
            "https://maven.neoforged.net/releases/net/md-5/SpecialSource/1.11.0/SpecialSource-1.11.0.jar"
        );

        // classifier（4 段）坐标
        let url3 = ForgeInstallerBase::resolve_download_url(
            base,
            "net.minecraftforge:forge:26.2-65.1.1:client",
        )
        .await;
        assert_eq!(
            url3,
            "https://maven.neoforged.net/releases/net/minecraftforge/forge/26.2-65.1.1/forge-26.2-65.1.1-client.jar"
        );
    }

    #[test]
    fn replace_arguments_with_populated_game_dir_resolves_patched_to_absolute_path() {
        // 回归：基类 game_dir 必须被填充，否则 `{PATCHED}`（内联 Maven 坐标
        // `[net.minecraftforge:forge:26.2-65.1.1:client]`）会解析成相对 `libraries\…`，
        // 导致 binarypatcher 的 --output 指向坏路径、processor 退出码 1。
        let base = base_with(r"C:\Games\.minecraft");
        let ip_obj = install_profile_with_data();
        let ip_map = ip_obj.as_object().expect("object");

        let resolved = base
            .replace_arguments(ip_map, &format!("{{PATCHED}}={{PATCHED_SHA}}"))
            .expect("replace_arguments 不应失败");

        let expected_abs = join_path(
            &join_path(r"C:\Games\.minecraft", "libraries"),
            &InstallerBase::maven_to_path("net.minecraftforge:forge:26.2-65.1.1:client")
                .replace('/', &std::path::MAIN_SEPARATOR.to_string()),
        );
        assert!(
            resolved.starts_with(&expected_abs),
            "应解析为绝对库路径，got: {resolved}"
        );
        // 不应是相对 `libraries\…`（修复前空 game_dir 的错误形态）
        assert!(
            !resolved.starts_with("libraries\\net\\"),
            "不应是相对 libraries 路径: {resolved}"
        );
    }

    #[test]
    fn binarypatcher_client_args_compose_cleanly() {
        // 诊断：对真实 binarypatcher(client) 参数做替换，打印最终传给 Java 的完整命令串，
        // 确认参数没有错位/缺参（此前 exit code 1 需确认是参数问题还是运行时）。
        let base = base_with(r"C:\Games\.minecraft");
        let ip_obj = serde_json::json!({
            "path": "net.minecraftforge:forge:26.2-65.1.1:shim",
            "data": {
                "PATCHED": { "client": "[net.minecraftforge:forge:26.2-65.1.1:client]" },
                "PATCHED_SHA": { "client": "'f9ef709fa7988febfca4c91b87d3d1ad8a438097'" },
                "MC_UNPACKED": { "client": "[net.minecraft:client:26.2]" },
                "BINPATCH": { "client": r"%BINPATCH" }
            }
        });
        // 模拟 install_forge 改写 BINPATCH.client 为 lzma 绝对路径（裸路径，quoting 归组装层）
        let lzma_dir = join_path(
            &join_path(&join_path(&base.game_dir, "libraries"), "net"),
            "minecraftforge",
        );
        let lzma_dir = join_path(&lzma_dir, "forge");
        let lzma_dir = join_path(&lzma_dir, "26.2-65.1.1");
        let binpatch_val = join_path(&lzma_dir, "client.lzma");
        let mut ip_mut = ip_obj;
        ip_mut["data"]["BINPATCH"]["client"] = serde_json::Value::String(binpatch_val.clone());
        let ip_map = ip_mut.as_object().expect("obj");

        let raw_args = "--clean {MINECRAFT_JAR} --output {PATCHED} --apply {BINPATCH} --data --unpatched --store --marker .forge_patched_minecraft";
        let args = base
            .replace_arguments(ip_map, raw_args)
            .expect("replace_arguments 不应失败");
        eprintln!("[binarypatcher client args] {args}");
        assert!(
            args.contains("--clean ") && args.contains("--apply ") && args.contains("--output "),
            "参数不完整: {args}"
        );
        // `{MINECRAFT_JAR}` 应指向 versions 目录下的 jar（分隔符可能是 \ 或 /）
        assert!(
            args.contains("versions") && args.contains("26.2.jar"),
            "{{MINECRAFT_JAR}} 应含 versions 目录与 26.2.jar: {args}"
        );
        assert!(
            args.contains("forge-26.2-65.1.1-client.jar"),
            "--output 应指向 forge client jar: {args}"
        );
        assert!(
            args.contains("client.lzma"),
            "--apply 应指向 client.lzma: {args}"
        );
        assert!(
            !args.contains("{BINPATCH}")
                && !args.contains("{PATCHED}")
                && !args.contains("{MINECRAFT_JAR}"),
            "未替换的占位符残留: {args}"
        );
        eprintln!("[binarypatcher client args] {args}");
    }

    #[test]
    fn binpatch_quoting_survives_command_line_splitting_with_spaced_version_dir() {
        // 回归：整合包 VersionDirName 含空格（如 "1.20.1-DeceasedCraft - Urban Zombie
        // Apocalypse"）时，binarypatcher 的 --apply 值曾被双重引号包裹：
        //   1) install 层把 data.BINPATCH.client 写成带引号路径（C# cmd /c 整串命令行
        //      时代的遗留；cmd 解析会消化一层引号）
        //   2) build_processor_args 对含空格参数再加一层引号 → ""path""
        // run_install_process 已改为 split_command_line 切词后逐参传 java：""path"" 在
        // 未闭合引号外的空格处被切分，路径劈成两个参数 → jopt invalid params → exit 1。
        // quoting 职责唯一归组装层，数据层必须存裸路径。
        let base = base_with(r"C:\Games\.minecraft");
        let spaced_version_dir = "26.2-DeceasedCraft - Urban Zombie Apocalypse";
        let lzma_dir = join_path(
            &join_path(
                &join_path(&join_path(&base.game_dir, "libraries"), "net"),
                "minecraftforge",
            ),
            "forge",
        );
        let lzma_dir = join_path(&lzma_dir, spaced_version_dir);
        let lzma_path = join_path(&lzma_dir, "client.lzma");

        let ip_obj = serde_json::json!({
            "path": "net.minecraftforge:forge:26.2-65.1.1:shim",
            "data": {
                "PATCHED": { "client": "[net.minecraftforge:forge:26.2-65.1.1:client]" },
                "MC_UNPACKED": { "client": "[net.minecraft:client:26.2]" },
                "BINPATCH": { "client": "\u{0}placeholder\u{0}" }
            }
        });
        // 模拟 install 层对 BINPATCH.client 的改写（修复后契约：裸路径，quoting 归组装层）
        let mut ip_mut = ip_obj;
        ip_mut["data"]["BINPATCH"]["client"] = serde_json::Value::String(lzma_path.clone());

        let processor = serde_json::json!({
            "jar": "net.minecraftforge:binarypatcher:1.1.1",
            "classpath": [],
            "args": [
                "--clean", "{MINECRAFT_JAR}",
                "--output", "{PATCHED}",
                "--apply", "{BINPATCH}"
            ]
        });
        let args = base
            .build_processor_args(
                ip_mut.as_object().expect("obj"),
                processor.as_object().expect("obj"),
            )
            .expect("build_processor_args 不应失败");

        let tokens = split_command_line(&args);
        let apply_value = tokens
            .iter()
            .position(|t| t == "--apply")
            .and_then(|i| tokens.get(i + 1));
        assert_eq!(
            apply_value.map(String::as_str),
            Some(lzma_path.as_str()),
            "--apply 必须切词为单个裸路径 token，实际 tokens: {tokens:?}"
        );
    }

    #[test]
    fn output_key_resolves_to_absolute_with_populated_game_dir_not_reparsed() {
        // 回归核心：`resolve_processor_output_path` 对二进制补丁输出键在此前空 game_dir 下
        // 拿到的是“相对 libraries 路径”，随后把它当 Maven 坐标再喂给 maven_to_path →
        // 日志 `无效的Maven坐标格式：libraries\net\…client.jar，至少需要3个部分`，
        // 且 --output 指向无盘符的坏路径。修复后 game_dir 非空 → 输出键为绝对路径，
        // resolve_processor_output_path 走 rooted 分支、不再触发该报错。
        let processed_key = base_with("")
            .replace_arguments(
                install_profile_with_data().as_object().expect("object"),
                "{PATCHED}".into(),
            )
            .expect("resolve");
        // 修复前形态：空 game_dir 得到相对 `libraries\net\…`
        assert!(
            processed_key.starts_with("libraries\\net\\minecraftforge\\forge\\"),
            "空 game_dir 应产生相对 libraries 路径：{processed_key}"
        );
        // 修复后形态：game_dir 非空 → 输出键为绝对、rooted，可直接归属 gameDir 前缀
        let populated_key = base_with(r"C:\Games\.minecraft")
            .replace_arguments(
                install_profile_with_data().as_object().expect("object"),
                "{PATCHED}".into(),
            )
            .expect("resolve");
        assert!(
            Path::new(&populated_key).is_absolute(),
            "应为绝对路径：{populated_key}"
        );
        assert!(
            populated_key
                .get(..r"C:\Games\.minecraft".len())
                .is_some_and(|h| h.eq_ignore_ascii_case(r"C:\Games\.minecraft")),
            "应以 gameDir 为前缀：{populated_key}"
        );
    }

    #[test]
    fn inline_maven_replacement_ignores_brackets_in_version_dir_name() {
        // 回归：整合包名含方括号（如 `Better MC [NEOFORGE] BMC5`）时，版本目录名会经
        // `{MINECRAFT_JAR}`/`{BINPATCH}` 等占位符注入 processor 参数。源
        // ReplaceInlineMavenCoordinates 把任意 `[...]` 当 Maven 坐标 →
        // `无效的Maven坐标: NEOFORGE` → `处理NeoForge处理器失败`。修复后仅替换能解析
        // 为 Maven 坐标的片段，路径中的 `[NEOFORGE]` 原样保留。
        let base = base_with(r"C:\.minecraft");
        let lzma_path =
            r"C:\.minecraft\libraries\net\neoforged\neoforge\Better MC [NEOFORGE] BMC5\client.lzma";
        let ip_obj = serde_json::json!({
            "data": {
                "BINPATCH": { "client": lzma_path },
                "PATCHED": { "client": "[net.neoforged:neoforge:21.1.176:client]" }
            }
        });
        let processor = serde_json::json!({
            "args": ["--clean", "{MINECRAFT_JAR}", "--apply", "{BINPATCH}", "--output", "{PATCHED}"]
        });

        let args = base
            .build_processor_args(ip_obj.as_object().unwrap(), processor.as_object().unwrap())
            .expect("含方括号的版本目录名不应导致安装失败");

        // 路径中的 `[NEOFORGE]` 原样保留，不得被当作坐标解析/替换
        assert!(
            args.contains("[NEOFORGE]"),
            "版本目录名中的方括号应原样保留: {args}"
        );
        // 真正的内联 Maven 坐标仍须被解析为绝对库路径
        assert!(
            args.contains("neoforge-21.1.176-client.jar"),
            "合法内联坐标仍应被解析: {args}"
        );
    }

    #[test]
    fn processor_args_with_space_are_quoted_after_replacements() {
        // 回归：args 中的占位符（如 {MC_PATH}）替换为带空格的路径后，
        // 必须被引号包围，否则 split_command_line 会按空格切碎参数。
        let base = base_with(r"C:\Games\My Modpack");
        let ip_obj = serde_json::json!({
            "data": {
                "MC_PATH": { "client": r"C:\Games\My Modpack\input.jar" }
            }
        });
        let processor = serde_json::json!({
            "args": ["--input", "{MC_PATH}"]
        });

        let args = base
            .build_processor_args(ip_obj.as_object().unwrap(), processor.as_object().unwrap())
            .expect("build_processor_args 不应失败");

        assert!(
            args.contains(r#""C:\Games\My Modpack\input.jar""#),
            "带空格路径未被正确引用: {args}"
        );
    }
}
