// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! JVM/游戏参数组装（B8，对应源：Services/LaunchExecutor.cs）
//!
//! 拆分说明：源 LaunchExecutor 类的"参数组装"与"进程/原生库"两部分拆为两个文件
//! （同一 struct，两个 impl 块）：
//! - 本文件（jvm_args.rs）：参数组装——SelectParams / GetClassPath / GetJVMParams
//!   （双重载）/ GetGameParams / GetMainClass / NameToUuid / GetDataDir 及私有辅助
//! - process.rs：launch / kill / natives（UnzipNatives / GetNatives /
//!   ParseJavaLibraryPath 等），由另一 Translator 并行编写
//!
//! 跨文件契约：`pub(crate) struct LaunchExecutor`，字段 `launch_name` / `game_dir`
//! 均为 pub(crate)（process.rs 的另一 impl 块需访问），构造签名
//! `new(launch_name: String, game_dir: String)` 对应源构造器
//! `LaunchExecutor(string launchName, string gameDir)`。
//!
//! ⚠️ 关键决策（详见翻译日志 p33-jvm-args.md）：
//! - 源 ParseGameJson / GetJVMParams / GetGameParams 用 ParamsMeta.Config 解析版本 JSON
//!   （C# 缺键 → null）；B1 的 params_meta::Config / Arguments 为全必填 serde 模型，
//!   无法表达缺键语义（legacy JSON 无 arguments 键、新版本 JSON 无 minecraftArguments 键）
//!   → 本文件经 serde_json::Value 手工访问字段复刻 C# null 语义
//!   （见 ParsedConfig / RawArguments），参数项对象仍用 params_meta::ParamEntry 反序列化
//!   （对应源 `ParamsJsonContent.Default.ParamEntry`）。
//! - GetClassPath / GetMainClass 与源一致，经 DefaultVersionLocator 读取
//!   CompleteVersionMetadata。
//! - 参数顺序 / 内容 / 替换令牌 / 分隔符逐字保留（特殊兼容点）。

use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::api::version::VersionLocator;
use crate::error::Error;
use crate::models::auth::AuthMode;
use crate::models::download::DownloadMirror;
use crate::models::launch::LaunchOptions;
use crate::models::params_meta::ParamEntry;
use crate::models::version_metadata::Library;
use crate::services::version::locator::DefaultVersionLocator;
use crate::util::lib_helper::{
    check_libs_ver, dedup_libs_by_path, is_class_path, is_rule_suitable, maven_to_path,
    merge_libraries, remove_conflicting_libraries, remove_libraries,
};
use crate::util::platform::{generate_uuid, get_separator};

/// 拆分后的启动参数，供平台 `JvmHost` 构造 `JvmLaunchPlan`。
pub(crate) struct SplitParams {
    pub jvm_args: Vec<String>,
    pub main_class: String,
    pub classpath: Vec<PathBuf>,
    pub game_args: Vec<String>,
}

/// 将拆分结果拼回完整 argv（与迁移前的 `select_params` 逐字一致）。
#[cfg(test)]
fn combine_split(split: SplitParams) -> Vec<String> {
    let mut params = split.jvm_args;
    if !split.classpath.is_empty() {
        params.push("-cp".to_string());
        params.push(join_classpath(&split.classpath));
    }
    params.push(split.main_class);
    params.extend(split.game_args);
    params
}

#[cfg(test)]
fn join_classpath(classpath: &[PathBuf]) -> String {
    let separator = get_separator();
    classpath
        .iter()
        .map(|path| path.to_string_lossy())
        .collect::<Vec<_>>()
        .join(separator)
}

/// `get_jvm_params` 会生成 `-cp ${classpath}`；拆出 classpath 字段后要移除这对参数，
/// 由平台 `JvmHost` 统一追加，避免重复 `-cp`。
fn strip_generated_classpath(args: &mut Vec<String>) {
    if let Some(index) = args
        .iter()
        .position(|arg| arg == "-cp")
        .filter(|index| args.get(index + 1).map(String::as_str) == Some("${classpath}"))
    {
        args.remove(index + 1);
        args.remove(index);
    }
}

/// 启动执行器（源：`internal sealed class LaunchExecutor : ILaunchExecutor`）
/// 本文件承载参数组装方法；进程启动 / 原生库解压方法在 process.rs 的另一 impl 块
pub(crate) struct LaunchExecutor {
    /// 启动器名（源：`_launchName`）
    pub(crate) launch_name: String,
    /// 游戏根目录（源：`_gameDir`）
    pub(crate) game_dir: String,
}

/// 版本 JSON 顶层解析载体（对应源 ParamsJsonContent.Config 的解析语义，
/// C# 各字段缺键 → null，此处以 Option 表达，见文件头决策说明）
struct ParsedConfig {
    /// 继承的父版本 ID（源：`Config.InheritsFrom`）
    inherits_from: Option<String>,
    /// 资源索引 ID（源：`config.AssetIndex?.Id`；本文件仅消费 Id）
    asset_index_id: Option<String>,
    /// 新版 arguments 对象（源：`Config.Arguments`，缺键 → null）
    arguments: Option<RawArguments>,
    /// 旧版 minecraftArguments（源：`Config.MinecraftArguments`）
    minecraft_arguments: Option<String>,
    /// JarMod 列表（issue #180；`jarmods` / `jarMods` 键，缺键 → None）。
    ///
    /// **非 Mojang 标准字段**：为 Qomicex 的 Technic 古董包支持而引入。缺失/空数组
    /// 时行为与引入前逐字一致（这是「对标准包零影响」的保证点）。
    jarmods: Option<Vec<String>>,
}

/// 新版 arguments 的 jvm/game 列表（对应源 ParamsJsonContent.Arguments）
/// 缺键 → None（源 `List<JsonElement>` 缺键 → null）
struct RawArguments {
    jvm: Option<Vec<Value>>,
    game: Option<Vec<Value>>,
}

/// 启动器设置的最大堆必须覆盖版本 JSON 自带值：现代 JSON 通常不含 `-Xmx`，
/// 若完全依赖 JSON，JVM 会回退到默认堆（物理内存的 1/4）。
fn apply_max_memory(jvm_list: &mut Vec<String>, max_memory_mb: i32) {
    jvm_list.retain(|arg| !arg.trim_start().starts_with("-Xmx"));
    jvm_list.push(format!("-Xmx{max_memory_mb}m"));
}

/// 宿主是否已通过 `extra_jvm_args` 自行指定 GC（`-XX:+Use*GC`）。
fn host_picks_gc(options: &LaunchOptions) -> bool {
    options
        .java_options
        .as_ref()
        .and_then(|j| j.extra_jvm_args.as_ref())
        .is_some_and(|args| {
            args.iter()
                .any(|arg| arg.starts_with("-XX:+Use") && arg.ends_with("GC"))
        })
}

impl LaunchExecutor {
    /// 创建启动执行器（源构造函数 `LaunchExecutor(string launchName, string gameDir)`）
    pub(crate) fn new(launch_name: String, game_dir: String) -> Self {
        Self {
            launch_name,
            game_dir,
        }
    }

    /// 生成完整启动参数数组（源：SelectParams，353-482 行）。
    /// 顺序逐字保留：JVM → mainClass → 游戏参数 → assetIndex → 账户 → classpath →
    /// 主 jar（Forge/NeoForge 跳过逻辑）→ 版本隔离目录 → OptiFine 兼容改写 → 令牌替换。
    ///
    /// 返回 argv 数组而非整串：元素里带空格的参数（如 `-Dfoo=a b`）必须原样传递，
    /// 任何后续 `join` + 重新切词都会把它拆坏。
    /// 对照用完整参数（仅测试校验拆分不改变顺序）；生产路径使用 `select_params_split`。
    #[cfg(test)]
    pub(crate) fn select_params(&self, options: &LaunchOptions) -> Result<Vec<String>, Error> {
        Ok(combine_split(self.select_params_split(options)?))
    }

    /// 拆分版参数组装：JVM 参数 / 主类 / classpath / 游戏参数。
    ///
    /// `select_params` 仍按同一顺序合并，保证桌面命令行逐字不变；平台
    /// `JvmHost` 使用拆分结果构造 `JvmLaunchPlan`。
    pub(crate) fn select_params_split(
        &self,
        options: &LaunchOptions,
    ) -> Result<SplitParams, Error> {
        let game_dir = self.effective_game_dir(options);
        let config = self.parse_game_json(&game_dir, &options.version)?;

        let mut jvm_args = self.get_jvm_params(options)?;
        strip_generated_classpath(&mut jvm_args);
        let main_class = self.get_main_class(options)?;
        let mut game_args = self.get_game_params(options)?;

        // 处理参数：获取 assetIndex（源 369-376 行；父版本为 null 时抛 ParamsException"获取AssetIndex错误"）
        let mut assets_index = config.asset_index_id.clone().unwrap_or_default();
        if assets_index.is_empty() {
            let Some(parent) = &config.inherits_from else {
                return Err(Error::Params {
                    message: "获取AssetIndex错误".to_string(),
                    source: None,
                });
            };
            let parent_config = self.parse_game_json(&game_dir, parent)?;
            // 源此处直接 `inheritsFromConfig.AssetIndex.Id`，父版本无 assetIndex 时 NRE
            // → 启动失败；Rust 以 Error::Params 表达同语义（见日志 p33 §7）
            assets_index = parent_config.asset_index_id.ok_or_else(|| Error::Params {
                message: format!(
                    "父版本 {parent} 缺少 assetIndex（源此处置 NullReferenceException）"
                ),
                source: None,
            })?;
        }

        // 处理账户（源 377-385 行）
        // 源：`AuthOptions?.Mode != AuthMode.Offline`（AuthOptions 为 null 时判为 Microsoft）
        let login_mode = if options.auth_options.as_ref().map(|a| a.mode) != Some(AuthMode::Offline)
        {
            "Microsoft"
        } else {
            "Legacy"
        };
        let mut options = options.clone();
        if login_mode == "Legacy" {
            // 源 `options.AuthOptions!` 空值容忍符：login_mode == Legacy 时 AuthOptions 必非空
            let auth = options
                .auth_options
                .as_mut()
                .expect("login_mode == Legacy 时 AuthOptions 必非空（源空值容忍符 `!`）");
            auth.uuid = Some(name_to_uuid(auth.name.as_deref().unwrap_or("")));
        }

        // 处理 ClassPath（源 387 行）
        let cp_libs = self.get_class_path(&options)?;

        let separator = get_separator();

        // 处理主 jar 路径（源 389-418 行，Forge/NeoForge 跳过逻辑逐字）
        let base_main_jar = Path::new(&game_dir)
            .join("versions")
            .join(&options.version)
            .join(format!("{}.jar", options.version));
        let main_jar_path = if !base_main_jar.is_file() {
            let mut skip = false;
            let main_class = self.get_main_class(&options)?.to_lowercase();
            if main_class.contains("bootstraplauncher.bootstrapper")
                || main_class.contains("bootstraplauncher.bootstraplauncher")
            {
                // 为 Forge/NeoForge 版本
                if assets_index.contains('.') {
                    let indexs: Vec<&str> = assets_index.split('.').collect();
                    if indexs.len() >= 2 {
                        // 源：Regex.Match(indexs[1] ?? "", @"^\d+") 取前导数字 → int.TryParse
                        let digits: String = indexs[1]
                            .chars()
                            .take_while(|c| c.is_ascii_digit())
                            .collect();
                        if let Ok(minor) = digits.parse::<i32>() {
                            // >= 1.17
                            skip = minor >= 17;
                        }
                    }
                } else if assets_index.chars().all(|c| c.is_ascii_digit()) {
                    // 22w42a+ 纯数字索引
                    skip = true;
                }
            }
            if skip {
                base_main_jar.to_string_lossy().into_owned()
            } else {
                // 源 `config!.InheritsFrom`：为 null 时 NRE → 启动失败；Rust 以 Error 表达
                let Some(parent) = &config.inherits_from else {
                    return Err(Error::Params {
                        message: "主 jar 不存在且无继承版本（源此处 config.InheritsFrom 为 null 抛 NullReferenceException）".to_string(),
                        source: None,
                    });
                };
                Path::new(&game_dir)
                    .join("versions")
                    .join(parent)
                    .join(format!("{parent}.jar"))
                    .to_string_lossy()
                    .into_owned()
            }
        } else {
            base_main_jar.to_string_lossy().into_owned()
        };

        // JarMod 注入（issue #180）：版本 JSON 声明 jarmods 时，把「主 jar + jarmods」
        // 合并到一个**派生 jar**（`{VDN}-jarmod.jar`）并用它顶替主 jar 在 classpath
        // 中的位置。
        //
        // 为什么不直接改主 jar：`locator.rs::get_miss_main_jar` 按 `downloads.client.sha1`
        // 强校验主 jar，不匹配即重新下载覆盖（启动前与装完后各一次）→ 改动会被静默抹掉。
        // 派生文件不是校验对象，因此该校验与重装/补全逻辑完全不受影响。
        //
        // 合并失败**不阻断启动**：回退到原主 jar（宁可少一层 jarmod，也不要因缓存写不
        // 进去而完全起不来）；失败原因写入启动日志便于排查。
        let jarmods = config.jarmods.as_deref().unwrap_or_default();
        let main_jar_path = if jarmods.is_empty() {
            main_jar_path
        } else {
            let base = PathBuf::from(&main_jar_path);
            match crate::services::jarmod::ensure_derived_jar(
                &game_dir,
                &options.version,
                &base,
                jarmods,
            ) {
                Ok(Some(derived)) => derived.to_string_lossy().into_owned(),
                Ok(None) => main_jar_path,
                Err(e) => {
                    // core 不依赖 tracing/log（与仓库内其它 core 模块一致用 eprintln!）；
                    // 合并失败**不阻断启动**：回退原主 jar，宁可少一层 jarmod 也不要
                    // 因缓存写不进去而完全起不来。
                    eprintln!(
                        "JarMod 合并失败（version={}）：{e}；回退到原版主 jar，该实例的 jarmod 内容不会生效",
                        options.version
                    );
                    main_jar_path
                }
            }
        };

        // 拼接 classpath（源 420-428 行：每库后接路径分隔符，最后接主 jar）
        let mut cp_libs_str = String::new();
        for cp in &cp_libs {
            let path = Path::new(&game_dir)
                .join("libraries")
                .join(maven_to_path(&cp.name));
            cp_libs_str.push_str(&path.to_string_lossy());
            cp_libs_str.push_str(separator);
        }
        cp_libs_str.push_str(&main_jar_path);

        // 平台 JvmHost 需要独立路径列表；顺序与 cp_libs_str 一致（库在前、主 jar 最后）。
        let mut classpath: Vec<PathBuf> = cp_libs
            .iter()
            .map(|cp| {
                Path::new(&game_dir)
                    .join("libraries")
                    .join(maven_to_path(&cp.name))
            })
            .collect();
        classpath.push(PathBuf::from(&main_jar_path));

        // 处理版本隔离路径（源 430-439 行）
        let game_version_dir = if options.version_isolation {
            Path::new(&game_dir)
                .join("versions")
                .join(&options.version)
                .to_string_lossy()
                .into_owned()
        } else {
            game_dir.clone()
        };

        // 处理 OptiFine 与 Forge 兼容（源 441-457 行）：移除 tweaker 及其前一参数，
        // 追加 --tweakClass 形式（若同时含两者，仅第一个分支生效，与源一致）
        // 拆分后 tweaker 只可能来自游戏参数（minecraftArguments / game 数组）。
        if let Some(index) = game_args
            .iter()
            .position(|p| p == "optifine.OptiFineTweaker")
        {
            game_args.remove(index);
            game_args.remove(index - 1);
            game_args.push("--tweakClass".to_string());
            game_args.push("optifine.OptiFineTweaker".to_string());
        } else if let Some(index) = game_args
            .iter()
            .position(|p| p == "optifine.OptiFineForgeTweaker")
        {
            game_args.remove(index);
            game_args.remove(index - 1);
            game_args.push("--tweakClass".to_string());
            game_args.push("optifine.OptiFineForgeTweaker".to_string());
        }

        // 替换参数（源 459-480 行，令牌与顺序逐字保留）。
        // 逐元素替换而非先 join：返回值是 argv，含空格的值必须留在同一元素里，
        // 不能再经过一次命令行切分（那会把 `-Dfoo=a b` 拆成两个参数）。
        let max_memory = options
            .java_options
            .as_ref()
            .map(|j| j.max_memory_mb)
            .unwrap_or(512);
        let natives_dir = Path::new(&game_dir)
            .join("versions")
            .join(&options.version)
            .join(format!("{}-natives", options.version))
            .to_string_lossy()
            .into_owned();
        let game_assets = Path::new(&game_dir)
            .join("assets")
            .to_string_lossy()
            .into_owned();
        let libraries_dir = Path::new(&game_dir)
            .join("libraries")
            .to_string_lossy()
            .into_owned();

        let uuid = options
            .auth_options
            .as_ref()
            .and_then(|a| a.uuid.clone())
            .unwrap_or_default();
        let access_token = options
            .auth_options
            .as_ref()
            .and_then(|a| a.access_token.clone())
            .unwrap_or_default();
        let player_name = options
            .auth_options
            .as_ref()
            .and_then(|a| a.name.clone())
            .unwrap_or_default();
        let authlib_injector_param = options
            .auth_options
            .as_ref()
            .and_then(|a| a.authlib_injector_param.clone());

        let replace_tokens = |value: &str| {
            value
                .replace("${max_memory}", &max_memory.to_string())
                .replace(
                    "${natives_directory}",
                    natives_dir.trim_end_matches(separator),
                )
                .replace("${launcher_name}", &self.launch_name)
                .replace("${classpath_separator}", separator)
                .replace("${game_assets}", game_assets.trim_end_matches(separator))
                .replace("${uuid}", &uuid)
                .replace("${user_properties}", "{}")
                .replace("${version_type}", &self.launch_name)
                .replace("${user_type}", login_mode)
                .replace("${auth_access_token}", &access_token)
                .replace("${assets_index_name}", &assets_index)
                .replace("${assets_root}", &game_assets)
                .replace("${classpath}", &cp_libs_str)
                .replace(
                    "${game_directory}",
                    game_version_dir.trim_end_matches(separator),
                )
                .replace("${version_name}", &options.version)
                .replace("${auth_uuid}", &uuid)
                .replace("${auth_player_name}", &player_name)
                .replace(
                    "${library_directory}",
                    libraries_dir.trim_end_matches(separator),
                )
                .replace("${launcher_version}", "23")
                // 源：`Replace("${authlib_injector_param}", options.AuthOptions?.AuthlibInjectorParam)`
                // C# 对 null 替换值抛 ArgumentNullException；Rust 以空串替换（见日志 ⚠️ 偏差）
                .replace(
                    "${authlib_injector_param}",
                    authlib_injector_param.as_deref().unwrap_or_default(),
                )
        };

        for param in &mut jvm_args {
            *param = replace_tokens(param);
        }
        for param in &mut game_args {
            *param = replace_tokens(param);
        }
        let main_class = replace_tokens(&main_class);
        jvm_args.retain(|param| !param.is_empty());
        game_args.retain(|param| !param.is_empty());

        Ok(SplitParams {
            jvm_args,
            main_class,
            classpath,
            game_args,
        })
    }

    /// 获取 classpath 库列表（源：GetClassPath，484-519 行）
    /// 有规则时逐规则 IsRuleSuitable（任一适合即加入，循环无 break，与源一致）+
    /// IsClassPath + 去重；无规则直接判定；沿 InheritsFrom 递归；
    /// 收尾 CheckLibsVer + RemoveConflictingLibraries
    pub(crate) fn get_class_path(&self, options: &LaunchOptions) -> Result<Vec<Library>, Error> {
        let game_dir = self.effective_game_dir(options);
        let locator = DefaultVersionLocator::new(game_dir, DownloadMirror::Official);
        let meta = locator
            .get_version_metadata(&options.version)
            .ok_or_else(|| Error::Params {
                message: format!("版本元数据未找到: {}", options.version),
                source: None,
            })?;

        let mut lib_list: Vec<Library> = Vec::new();

        for lib in &meta.libraries {
            match &lib.rules {
                Some(rules) if !rules.is_empty() => {
                    for rule in rules {
                        if is_rule_suitable(Some(rule)) {
                            if is_class_path(lib) && !lib_list.contains(lib) {
                                lib_list.push(lib.clone());
                            }
                        }
                    }
                }
                _ => {
                    if is_class_path(lib) && !lib_list.contains(lib) {
                        lib_list.push(lib.clone());
                    }
                }
            }
        }

        // 源：InheritsFrom 非空时递归父版本（options 仅替换 Version）
        if let Some(parent) = &meta.inherits_from {
            if !parent.is_empty() {
                let mut parent_options = options.clone();
                parent_options.version = parent.clone();
                // 同 extra_game_args：只在根版本合并/排除一次
                parent_options.extra_libraries = None;
                parent_options.remove_libraries = None;
                lib_list.extend(self.get_class_path(&parent_options)?);
            }
        }

        // 启动器注入的额外库：同名覆盖、其余追加。放在继承链之后，才能覆盖到父版本条目
        if let Some(extra) = &options.extra_libraries {
            merge_libraries(&mut lib_list, extra);
        }
        // 指定排除的库：放在 extras 之后，显式排除优先
        if let Some(remove) = &options.remove_libraries {
            remove_libraries(&mut lib_list, remove);
        }

        // 源：LibHelper.RemoveConflictingLibraries(LibHelper.CheckLibsVer(LibList))
        // ⚠️ 偏差（bug 修复）：check_libs_ver 现按 natives 角色分组（lib_helper.rs
        // get_lib_group_key），使 natives 分类器条目不再被普通条目折叠——但 Mojang 官方
        // JSON（如 1.16.5）的 natives 条目同样带 artifact，且与普通条目指向**同一个 jar**，
        // 两者都满足 is_class_path → classpath 会出现重复路径。再按路径去重，保证
        // 每个 jar 只出现一次（保留首次出现顺序）。
        Ok(dedup_libs_by_path(remove_conflicting_libraries(
            check_libs_ver(lib_list),
        )))
    }

    /// 获取主类名（源：GetMainClass，540-554 行）
    /// 经 DefaultVersionLocator 读取元数据；MainClass 为空 → 沿 InheritsFrom 递归；
    /// 仍无 → ParamsException("MainClass键不存在 (Version: {version})")
    pub(crate) fn get_main_class(&self, options: &LaunchOptions) -> Result<String, Error> {
        let game_dir = self.effective_game_dir(options);
        self.get_main_class_inner(&game_dir, &options.version)
    }

    fn get_main_class_inner(&self, game_dir: &str, version: &str) -> Result<String, Error> {
        let locator = DefaultVersionLocator::new(game_dir.to_string(), DownloadMirror::Official);
        let Some(meta) = locator.get_version_metadata(version) else {
            // 源：meta 为 null → mainClass 为 null → 无继承可查 → 抛 ParamsException
            return Err(Error::Params {
                message: format!("MainClass键不存在 (Version: {version})"),
                source: None,
            });
        };
        if !meta.main_class.is_empty() {
            return Ok(meta.main_class);
        }
        if let Some(parent) = &meta.inherits_from {
            if !parent.is_empty() {
                return self.get_main_class_inner(game_dir, parent);
            }
        }
        Err(Error::Params {
            message: format!("MainClass键不存在 (Version: {version})"),
            source: None,
        })
    }

    /// 获取 JVM 参数列表（源：GetJVMParams(options)，即双重载的 addDefaultParams=true）
    /// pub(crate)：process.rs 的 ParseJavaLibraryPath 使用
    pub(crate) fn get_jvm_params(&self, options: &LaunchOptions) -> Result<Vec<String>, Error> {
        self.get_jvm_params_inner(options, true)
    }

    /// 获取 JVM 参数列表（源：GetJVMParams(LaunchOptions, bool addDefaultParams)，576-698 行）
    /// 默认参数集 / InheritsFrom 递归 / legacy 分支 / 元素规则判定的顺序逐字保留
    pub(crate) fn get_jvm_params_inner(
        &self,
        options: &LaunchOptions,
        add_default_params: bool,
    ) -> Result<Vec<String>, Error> {
        let game_dir = self.effective_game_dir(options);
        let mut jvm_list: Vec<String> = Vec::new();
        let max_memory = options
            .java_options
            .as_ref()
            .map(|j| j.max_memory_mb)
            .unwrap_or(512);
        if options.version.is_empty() {
            // 源：ArgumentException("Version cannot be null or empty.", nameof(options.Version))
            return Err(Error::Params {
                message: "Version cannot be null or empty.".to_string(),
                source: None,
            });
        }

        let config = self.parse_game_json(&game_dir, &options.version)?;

        if add_default_params {
            // 添加默认参数（源 607-632 行，顺序逐字）。
            // 宿主已自行指定 GC（如 ZGC）时必须跳过 G1 默认，否则 JVM 报
            // "Multiple garbage collectors selected" 直接启动失败。
            if !host_picks_gc(options) {
                jvm_list.push("-XX:+UseG1GC".to_string());
                jvm_list.push("-XX:-UseAdaptiveSizePolicy".to_string());
            }
            jvm_list.push("-XX:-OmitStackTraceInFastThrow".to_string());
            jvm_list.push("-Dfml.ignoreInvalidMinecraftCertificates=True".to_string());
            jvm_list.push("-Dfml.ignorePatchDiscrepancies=True".to_string());
            jvm_list.push("-Dlog4j2.formatMsgNoLookups=true".to_string());
            // 游戏 stdout/stderr 默认走系统代码页（中文 Windows = GBK），后端按 UTF-8
            // lossy 解码 → 实时日志中文变乱码（issue #386）。这两个管道由启动器独占，
            // 强制 UTF-8：JDK 8–17 读 `sun.stdout.encoding`，JDK 18+（JEP 400）读
            // `stdout.encoding`，两套都写，旧 JDK 忽略不认识的属性。
            // 刻意不设 `-Dfile.encoding`：那会改变模组读写文件时的默认字符集。
            jvm_list.push("-Dsun.stdout.encoding=UTF-8".to_string());
            jvm_list.push("-Dsun.stderr.encoding=UTF-8".to_string());
            jvm_list.push("-Dstdout.encoding=UTF-8".to_string());
            jvm_list.push("-Dstderr.encoding=UTF-8".to_string());

            if let Some(extra) = &options.java_options {
                if let Some(args) = &extra.extra_jvm_args {
                    jvm_list.extend(args.iter().cloned());
                }
            }

            // Windows 适配（源 619-628 行：IsWindows 且 OS 主版本 >= 10）
            // 精确实现：读注册表 CurrentMajorVersionNumber（Win10/11 = 10），
            // 与源 Environment.OSVersion.Version.Major 语义一致；读取失败按 0 处理
            // （Windows 7/8/8.1 源不加这两个参数）
            if cfg!(windows) && windows_major_version().unwrap_or(0) >= 10 {
                jvm_list.push("-Dos.name=Windows 10".to_string());
                jvm_list.push("-Dos.version=10.0".to_string());
            }

            jvm_list.push(format!("-Dminecraft.launcher.brand={}", self.launch_name));
            jvm_list.push("-Dminecraft.launcher.version=23".to_string());
        }

        // 处理 InheritsFrom（源 635-640 行，位于 legacy 检查之前，顺序逐字）
        if let Some(parent) = &config.inherits_from {
            if !parent.is_empty() {
                let mut parent_options = options.clone();
                parent_options.version = parent.clone();
                jvm_list.extend(self.get_jvm_params_inner(&parent_options, false)?);
            }
        }

        // 旧版 Modloader Json（LiteLoader 等）兼容（源 642-653 行）：
        // `config!.Arguments?.Jvm is null` —— arguments 缺失或 jvm 缺失均进入该分支
        let Some(jvm_items) = config.arguments.as_ref().and_then(|a| a.jvm.as_ref()) else {
            jvm_list.push("-Djava.library.path=${natives_directory}".to_string());
            jvm_list.push("-cp".to_string());
            jvm_list.push("${classpath}".to_string());
            jvm_list.push("${authlib_injector_param}".to_string());
            // ZGC 不接受固定新生代大小（-Xmn），宿主自带 GC 时不再注入该默认值。
            if !host_picks_gc(options) {
                jvm_list.push("-Xmn256m".to_string());
            }
            if add_default_params {
                apply_max_memory(&mut jvm_list, max_memory);
            }
            return Ok(jvm_list); // 旧版兼容
        };

        // 处理当前 json 的 jvm（源 655-696 行）
        for element in jvm_items {
            if element.is_object() {
                // 源：JsonSerializer.Deserialize(element, ParamsJsonContent.Default.ParamEntry)
                let entry: ParamEntry =
                    serde_json::from_value(element.clone()).map_err(|e| Error::Params {
                        message: "JVM 参数项解析失败".to_string(),
                        source: Some(Box::new(e)),
                    })?;

                // 源：`entry?.Rules is { Count: > 0 }` 时逐规则判定，任一适合 → shouldAdd；
                // 无规则/规则为空 → 保持 false（该对象不加入，quirk 保留）
                let mut should_add = false;
                if let Some(rules) = &entry.rules {
                    if !rules.is_empty() {
                        for rule in rules {
                            if is_rule_suitable(Some(rule)) {
                                should_add = true;
                                break;
                            }
                        }
                    }
                }

                if should_add {
                    match &entry.value {
                        Value::String(s) => {
                            if !s.contains("-Dos.version=") && !s.contains("-Dos.name=") {
                                jvm_list.push(s.to_string());
                            }
                        }
                        Value::Array(items) => {
                            for v in items {
                                // 源 `v.GetString()!`：非字符串元素 → null → NRE
                                let Some(s) = v.as_str() else {
                                    return Err(Error::Params {
                                        message: "JVM 参数值元素非字符串（源此处 GetString() 为 null → NullReferenceException）".to_string(),
                                        source: None,
                                    });
                                };
                                if !s.contains("-Dos.version=") && !s.contains("-Dos.name=") {
                                    jvm_list.push(s.to_string());
                                }
                            }
                        }
                        // 源：value 为其他 ValueKind（Undefined/Number 等）时两分支均不进入
                        _ => {}
                    }
                }
            } else if let Some(s) = element.as_str() {
                if !s.contains("-Dos.version=") && !s.contains("-Dos.name=") {
                    jvm_list.push(s.to_string());
                }
            }
        }
        if add_default_params {
            apply_max_memory(&mut jvm_list, max_memory);
        }
        Ok(jvm_list)
    }

    /// 获取游戏参数列表（源：GetGameParams，700-784 行）。
    /// 顺序逐字保留：InheritsFrom 递归（JoinServer/JoinWorld 置 null）→ legacy
    /// minecraftArguments → game 列表 → JoinServer/JoinWorld（quickPlay 判定）
    pub(crate) fn get_game_params(&self, options: &LaunchOptions) -> Result<Vec<String>, Error> {
        let game_dir = self.effective_game_dir(options);
        let mut game_list: Vec<String> = Vec::new();
        if options.version.is_empty() {
            // 源：ArgumentException("Version cannot be null or empty.", nameof(options.Version))
            return Err(Error::Params {
                message: "Version cannot be null or empty.".to_string(),
                source: None,
            });
        }

        let config = self.parse_game_json(&game_dir, &options.version)?;

        // 处理 InheritsFrom（源 723-729 行：JoinServer/JoinWorld 置 null 后递归）
        if let Some(parent) = &config.inherits_from {
            if !parent.is_empty() {
                let mut parent_options = options.clone();
                parent_options.version = parent.clone();
                parent_options.join_server = None;
                parent_options.join_world = None;
                // 额外参数只在最外层追加一次，继承链重复会生成重复的 --width。
                parent_options.extra_game_args = None;
                game_list.extend(self.get_game_params(&parent_options)?);
            }
        }

        // 处理当前 json 的 game（源 730-755 行）
        match &config.arguments {
            None => {
                // 源：`config!.Arguments is null` → MinecraftArguments.Split(' ')
                let Some(minecraft_arguments) = &config.minecraft_arguments else {
                    // 源：MinecraftArguments 为 null → NullReferenceException → 启动失败
                    return Err(Error::Params {
                        message:
                            "缺少 minecraftArguments（源此处为 null → NullReferenceException）"
                                .to_string(),
                        source: None,
                    });
                };
                // C# string.Split(' ') 保留空元素（无 RemoveEmptyEntries），split(' ') 同语义
                game_list.extend(minecraft_arguments.split(' ').map(String::from));
                // legacy 版本在 match 内提前返回，注入参数必须在这之前追加。
                append_extra_game_args(&mut game_list, options);
                return Ok(game_list);
            }
            Some(args) => {
                let Some(game_items) = &args.game else {
                    // 源：Arguments.Game 为 null → foreach → NullReferenceException → 启动失败
                    return Err(Error::Params {
                        message:
                            "arguments 缺少 game 列表（源此处为 null → NullReferenceException）"
                                .to_string(),
                        source: None,
                    });
                };
                for element in game_items {
                    if element.is_object() {
                        // 源：JsonSerializer.Deserialize(element, ParamsJsonContent.Default.ParamEntry)
                        let entry: ParamEntry =
                            serde_json::from_value(element.clone()).map_err(|e| Error::Params {
                                message: "游戏参数项解析失败".to_string(),
                                source: Some(Box::new(e)),
                            })?;
                        // 源：`entry?.Rules is { Count: > 0 } → continue`（带规则的对象整体跳过）
                        if let Some(rules) = &entry.rules {
                            if !rules.is_empty() {
                                continue;
                            }
                        }
                        match &entry.value {
                            Value::String(s) => game_list.push(s.to_string()),
                            Value::Array(items) => {
                                for v in items {
                                    // 源 `v.GetString()!`：非字符串元素 → null → NRE
                                    let Some(s) = v.as_str() else {
                                        return Err(Error::Params {
                                            message: "游戏参数值元素非字符串（源此处 GetString() 为 null → NullReferenceException）".to_string(),
                                            source: None,
                                        });
                                    };
                                    game_list.push(s.to_string());
                                }
                            }
                            // 源：value 为其他 ValueKind 时两分支均不进入
                            _ => {}
                        }
                    } else if let Some(s) = element.as_str() {
                        game_list.push(s.to_string());
                    }
                }
            }
        }

        // JoinServer / JoinWorld（源 757-780 行）
        if let Some(join_server) = &options.join_server {
            if !join_server.is_empty() {
                if is_quick_play_supported(config.asset_index_id.as_deref()) {
                    game_list.push("--quickPlayMultiplayer".to_string());
                    // 源此处未 NormalizeArg（逐字保留）
                    game_list.push(join_server.clone());
                } else {
                    let (server, port) = parse_server_address(join_server);
                    game_list.push("--server".to_string());
                    game_list.push(server);
                    game_list.push("--port".to_string());
                    game_list.push(port.to_string());
                }
            }
        }
        let world = options.join_world.clone().unwrap_or_default();
        if !world.is_empty() {
            if is_quick_play_supported(config.asset_index_id.as_deref()) {
                game_list.push("--quickPlaySingleplayer".to_string());
                game_list.push(world);
            }
        }

        // 启动器注入的游戏参数（窗口大小 / 全屏等）放最后，同名参数后出现者生效。
        append_extra_game_args(&mut game_list, options);

        Ok(game_list)
    }

    /// 获取数据目录（源：GetDataDir，815-833 行，static → 关联函数）
    /// 优先 QOMICEX_HOME 环境变量；其次 LocalApplicationData/qomicex-launcher；
    /// 若该目录存在 .qomicex-bootstrap 文件则读取其内容（Trim）作为自定义目录。
    /// pub(crate)：process.rs 启动失败日志路径使用

    /// 解析版本 JSON（对应源 ParseGameJson + JsonSerializer.Deserialize<Config>，556-574 行）
    /// ⚠️ B1 的 params_meta::Config 为全必填 serde 模型，无法表达 C# "缺键 → null" 语义
    /// （legacy JSON 无 arguments 键、新版本 JSON 无 minecraftArguments 键），故按
    /// serde_json::Value 手工访问字段，复刻 C# null 语义（见文件头决策说明）
    fn parse_game_json(&self, game_dir: &str, version: &str) -> Result<ParsedConfig, Error> {
        let json = self.read_version_json(game_dir, version)?;

        // 源：JSON "null" → Config null → ParamsException("版本Json解析失败")；
        // 其他非对象形态 → JsonException（同样以"版本Json解析失败"承载）
        let root: Value = serde_json::from_str(&json).map_err(|e| Error::Params {
            message: "版本Json解析失败".to_string(),
            source: Some(Box::new(e)),
        })?;
        let Some(obj) = root.as_object() else {
            return Err(parse_json_failed());
        };

        let inherits_from = match obj.get("inheritsFrom") {
            None | Some(Value::Null) => None, // 源：缺键 / null → InheritsFrom null
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(parse_json_failed()), // 源 JsonException
        };

        // 源仅消费 `config.AssetIndex?.Id`；此处只提取 Id（缺键 → null）
        let asset_index_id = match obj.get("assetIndex") {
            None | Some(Value::Null) => None,
            Some(Value::Object(a)) => match a.get("id") {
                None | Some(Value::Null) => None, // 源：AssetIndex.Id 为 null
                Some(Value::String(s)) => Some(s.clone()),
                Some(_) => return Err(parse_json_failed()),
            },
            Some(_) => return Err(parse_json_failed()), // 源 JsonException
        };

        // 源 Arguments 记录：缺键 → null；jvm/game 缺键 → null；非数组 → JsonException
        let arguments = match obj.get("arguments") {
            None | Some(Value::Null) => None, // 源：Arguments 为 null
            Some(Value::Object(a)) => {
                let jvm = match a.get("jvm") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(items)) => Some(items.clone()),
                    Some(_) => return Err(parse_json_failed()),
                };
                let game = match a.get("game") {
                    None | Some(Value::Null) => None,
                    Some(Value::Array(items)) => Some(items.clone()),
                    Some(_) => return Err(parse_json_failed()),
                };
                Some(RawArguments { jvm, game })
            }
            // 源：arguments 为字符串等非对象 → JsonException（B1 的 VersionArguments::Old
            // 形态仅存在于 CompleteVersionMetadata 解析路径，本文件不采用，见日志 p33）
            Some(_) => return Err(parse_json_failed()),
        };

        let minecraft_arguments = match obj.get("minecraftArguments") {
            None | Some(Value::Null) => None, // 源：缺键 → null
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return Err(parse_json_failed()), // 源 JsonException
        };

        // JarMod（issue #180）：解析失败**不报错**——它是 Qomicex 扩展字段，
        // 畸形值不应让一个原本能启动的实例起不来；仅视为「无 jarmod」。
        let jarmods = crate::services::jarmod::jarmods_from_json(&root);

        Ok(ParsedConfig {
            inherits_from,
            asset_index_id,
            arguments,
            minecraft_arguments,
            jarmods,
        })
    }

    /// 读取版本 JSON 文本（源：File.ReadAllText，路径
    /// Path.Combine(_gameDir, "versions", version, "{version}.json")）
    /// 源 IO 异常（文件不存在等）向上传播 → 启动失败；Rust 以 Error::Params 承载（见日志 p33）
    fn read_version_json(&self, game_dir: &str, version: &str) -> Result<String, Error> {
        let path = Path::new(game_dir)
            .join("versions")
            .join(version)
            .join(format!("{version}.json"));
        std::fs::read_to_string(&path).map_err(|e| Error::Params {
            message: format!("读取版本JSON失败: {}", path.display()),
            source: Some(Box::new(e)),
        })
    }
}

/// 离线 UUID（源：NameToUuid，521-538 行，public static）
/// 算法与 util/platform.rs 的 generate_uuid 完全一致（MD5("OfflinePlayer:{name}")，
/// 改写第 6 字节版本位 0x30 与第 8 字节变体位 0x80，小写 hex），直接复用
pub(crate) fn name_to_uuid(name: &str) -> String {
    generate_uuid(name)
}

/// 参数规范化（源：NormalizeArg，786-793 行，实例方法）：空 → ""；Trim；
/// 含空格且首尾均非双引号 → 加双引号
/// 追加启动器注入的游戏参数。
///
/// 返回值是 argv：含空白的参数整体作为**一个元素**保留，不再加引号（旧的
/// `split_command_line` 二次切分已移除，引号会原样传给子进程）；空条目直接丢弃。
fn append_extra_game_args(game_list: &mut Vec<String>, options: &LaunchOptions) {
    let Some(extra) = &options.extra_game_args else {
        return;
    };
    for arg in extra {
        let trimmed = arg.trim();
        if trimmed.is_empty() {
            continue;
        }
        game_list.push(trimmed.to_string());
    }
}

pub(crate) fn normalize_arg(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let value = value.trim();
    if value.contains(' ') && !value.starts_with('"') && !value.ends_with('"') {
        return format!("\"{value}\"");
    }
    value.to_string()
}

/// 是否支持 quickPlay（源：IsQuickPlaySupported，795-801 行，static）
/// assetIndex.Id 可解析为整数且 >= 4；空 / 不可解析 → false
fn is_quick_play_supported(asset_index_id: Option<&str>) -> bool {
    let Some(index_id) = asset_index_id else {
        return false;
    };
    if index_id.is_empty() {
        return false;
    }
    index_id.parse::<i32>().map(|n| n >= 4).unwrap_or(false)
}

/// 解析服务器地址（源：ParseServerAddress，803-813 行，static）
/// 最后一个 ':' 之后可解析为端口 → (server, port)；否则 (address, 25565)
/// ⚠️ 偏差：.NET int.TryParse 容忍首尾空白，Rust parse::<i32> 不允许（理论场景，见日志 p33）
fn parse_server_address(address: &str) -> (String, i32) {
    if let Some(idx) = address.rfind(':') {
        if idx > 0 {
            let server = &address[..idx];
            let port_str = &address[idx + 1..];
            if let Ok(port) = port_str.parse::<i32>() {
                return (server.to_string(), port);
            }
        }
    }
    (address.to_string(), 25565)
}

/// 源 JsonSerializer.Deserialize<Config> 抛 JsonException → Error::Params("版本Json解析失败")
fn parse_json_failed() -> Error {
    Error::Params {
        message: "版本Json解析失败".to_string(),
        source: None,
    }
}

/// 本地应用数据目录（对应 .NET Environment.SpecialFolder.LocalApplicationData）：
/// Windows → %LOCALAPPDATA%；macOS → ~/.local/share；Linux → $XDG_DATA_HOME 或 ~/.local/share
/// ⚠️ UNMAPPED：std 无 SpecialFolder API；按 .NET 官方映射近似

/// Windows 主版本号（对应 .NET Environment.OSVersion.Version.Major）。
///
/// 读注册表 `HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion` 的
/// `CurrentMajorVersionNumber`（REG_DWORD，Win10/11 = 10，Win7 = 6）。
/// 与 scanner.rs 的 reg query 方案一致（零依赖）；非 Windows 或读取失败返回 None。
fn windows_major_version() -> Option<u32> {
    #[cfg(windows)]
    {
        let out = std::process::Command::new("reg")
            .args([
                "query",
                r"HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion",
                "/v",
                "CurrentMajorVersionNumber",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text
            .lines()
            .find(|l| l.contains("CurrentMajorVersionNumber"))?;
        let value = line.split_whitespace().last()?;
        u32::from_str_radix(value.trim_start_matches("0x"), 16).ok()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{LaunchExecutor, apply_max_memory, combine_split};

    #[test]
    fn appends_max_memory_when_json_has_none() {
        let mut args = vec!["-XX:+UseG1GC".to_string()];
        apply_max_memory(&mut args, 7936);
        assert_eq!(
            args,
            vec!["-XX:+UseG1GC".to_string(), "-Xmx7936m".to_string()]
        );
    }

    #[test]
    fn replaces_json_max_memory() {
        let mut args = vec!["-Xmx4G".to_string(), "-Dfoo=bar".to_string()];
        apply_max_memory(&mut args, 7936);
        assert_eq!(args, vec!["-Dfoo=bar".to_string(), "-Xmx7936m".to_string()]);
    }

    /// issue #386：实时日志乱码的根因是游戏 stdout 走系统代码页。默认参数必须给
    /// JDK 8–17（`sun.*`）与 JDK 18+（JEP 400，无前缀）两套属性；只给一套会让
    /// 另一半 JDK 继续输出 GBK。
    #[test]
    fn default_params_force_utf8_console_encoding() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-jvm-encoding-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","arguments":{"jvm":[],"game":[]},"assetIndex":{"id":"1"}}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            ..Default::default()
        };
        let args = executor.get_jvm_params(&options).unwrap();
        for prop in [
            "-Dsun.stdout.encoding=UTF-8",
            "-Dsun.stderr.encoding=UTF-8",
            "-Dstdout.encoding=UTF-8",
            "-Dstderr.encoding=UTF-8",
        ] {
            assert!(args.iter().any(|a| a == prop), "缺少 {prop}: {args:?}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启动器注入的窗口参数只追加一次，且位于继承链生成的参数之后
    /// （同名参数后者生效，不能被父版本参数盖回）。
    #[test]
    fn extra_game_args_appended_once_after_inherited_params() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-extra-game-args-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let versions = dir.join("versions");
        std::fs::create_dir_all(versions.join("parent")).unwrap();
        std::fs::create_dir_all(versions.join("child")).unwrap();
        std::fs::write(
            versions.join("parent").join("parent.json"),
            r#"{"id":"parent","arguments":{"game":["--parent-arg"]},"assetIndex":{"id":"1"}}"#,
        )
        .unwrap();
        std::fs::write(
            versions.join("child").join("child.json"),
            r#"{"id":"child","inheritsFrom":"parent","arguments":{"game":["--child-arg"]},"assetIndex":{"id":"1"}}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "child".to_string(),
            extra_game_args: Some(vec![
                "--width".to_string(),
                "1280".to_string(),
                "--height".to_string(),
                "720".to_string(),
            ]),
            ..Default::default()
        };
        let args = executor.get_game_params(&options).unwrap();
        assert_eq!(
            &args[args.len() - 4..],
            ["--width", "1280", "--height", "720"]
        );
        assert_eq!(args.iter().filter(|a| *a == "--width").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧版 `minecraftArguments` 分支提前 return，注入参数也必须追加。
    #[test]
    fn extra_game_args_are_appended_for_legacy_minecraft_arguments() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-legacy-extra-args-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("legacy");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("legacy.json"),
            r#"{"id":"legacy","minecraftArguments":"--username ${auth_player_name}"}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "legacy".to_string(),
            extra_game_args: Some(vec![
                "--width".to_string(),
                "1280".to_string(),
                "--height".to_string(),
                "720".to_string(),
            ]),
            ..Default::default()
        };
        let args = executor.get_game_params(&options).unwrap();
        assert_eq!(
            &args[args.len() - 4..],
            ["--width", "1280", "--height", "720"]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 含空白的参数整体作为一个 argv 元素保留（不再加引号，core 不再二次切词）；
    /// 空条目直接丢弃。
    #[test]
    fn extra_game_args_keep_whitespace_and_drop_empty() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-extra-args-quote-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","arguments":{"game":[]},"assetIndex":{"id":"1"}}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            extra_game_args: Some(vec![
                "--title".to_string(),
                "a\tb".to_string(),
                String::new(),
                "   ".to_string(),
            ]),
            ..Default::default()
        };
        let args = executor.get_game_params(&options).unwrap();
        assert_eq!(&args[args.len() - 2..], ["--title", "a\tb"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 主仓切好的 argv 必须原样传到子进程：含空格的单个参数经
    /// `select_params` 后仍是同一个元素（PR #491：曾被 join + 二次切分拆成两个）。
    #[test]
    fn select_params_keeps_argv_elements_with_spaces_intact() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-select-params-args-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
                "releaseTime":"2023-06-12T00:00:00+00:00","time":"2023-06-12T00:00:00+00:00",
                "arguments":{"jvm":[],"game":[]},"assetIndex":{"id":"1","sha1":"","size":0,"totalSize":0,"url":""},"libraries":[]}"#,
        )
        .unwrap();
        // select_params 要求主 jar 存在，否则会走 inherits 分支报错。
        std::fs::write(version_dir.join("1.20.1.jar"), b"").unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            java_options: Some(crate::models::launch::JavaOptions {
                extra_jvm_args: Some(vec!["-Dfoo=a b".to_string()]),
                max_memory_mb: 512,
                ..Default::default()
            }),
            ..Default::default()
        };
        let args = executor.select_params(&options).unwrap();
        assert!(args.iter().any(|a| a == "-Dfoo=a b"), "{args:?}");
        assert!(!args.iter().any(|a| a == "-Dfoo=a"), "{args:?}");
        assert!(!args.iter().any(|a| a == "b"), "{args:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 拆分后的四段重新拼接必须与完整 argv 完全一致（迁移 JvmHost 的行为基线）。
    #[test]
    fn split_params_recombine_to_same_argv() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-jvm-split-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","type":"release","mainClass":"net.minecraft.client.main.Main",
                "releaseTime":"2023-06-12T00:00:00+00:00","time":"2023-06-12T00:00:00+00:00",
                "arguments":{"jvm":[],"game":["--username","${auth_player_name}"]},"assetIndex":{"id":"1","sha1":"","size":0,"totalSize":0,"url":""},"libraries":[]}"#,
        )
        .unwrap();
        std::fs::write(version_dir.join("1.20.1.jar"), b"").unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            ..Default::default()
        };

        let full = executor.select_params(&options).unwrap();
        let split = executor.select_params_split(&options).unwrap();
        assert!(
            split
                .classpath
                .iter()
                .any(|path| path.ends_with("1.20.1.jar"))
        );
        assert_eq!(full, combine_split(split));
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn extra_gc_args_replace_default_g1() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-jvm-gc-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.20.1");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.20.1.json"),
            r#"{"id":"1.20.1","arguments":{"jvm":[],"game":[]},"assetIndex":{"id":"1"}}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            java_options: Some(crate::models::launch::JavaOptions {
                extra_jvm_args: Some(vec!["-XX:+UseZGC".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let args = executor.get_jvm_params(&options).unwrap();
        assert!(!args.iter().any(|a| a == "-XX:+UseG1GC"), "{args:?}");
        assert!(args.iter().any(|a| a == "-XX:+UseZGC"), "{args:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧版 JSON（无 `arguments.jvm`）会注入 `-Xmn256m`，而 ZGC 不接受该参数；
    /// 宿主自带 GC 时必须一并省掉。
    #[test]
    fn legacy_json_drops_young_gen_size_when_host_picks_gc() {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-jvm-gc-legacy-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let version_dir = dir.join("versions").join("1.7.10");
        std::fs::create_dir_all(&version_dir).unwrap();
        std::fs::write(
            version_dir.join("1.7.10.json"),
            r#"{"id":"1.7.10","minecraftArguments":"--username ${auth_player_name}"}"#,
        )
        .unwrap();

        let executor =
            LaunchExecutor::new("Qomicex".to_string(), dir.to_string_lossy().into_owned());
        let mut options = crate::models::launch::LaunchOptions {
            version: "1.7.10".to_string(),
            java_options: Some(crate::models::launch::JavaOptions {
                extra_jvm_args: Some(vec!["-XX:+UseZGC".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let args = executor.get_jvm_params(&options).unwrap();
        assert!(!args.iter().any(|a| a == "-Xmn256m"), "{args:?}");

        // 未指定 GC 时保持原行为。
        options.java_options.as_mut().unwrap().extra_jvm_args = None;
        let args = executor.get_jvm_params(&options).unwrap();
        assert!(args.iter().any(|a| a == "-Xmn256m"), "{args:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 启动器注入的额外库：name 完全相同则覆盖版本 JSON 条目，不同则追加（loongarch / freebsd 自编译库依赖此行为）。
    #[test]
    fn extra_libraries_override_same_name_and_append_others() {
        use crate::models::version_metadata::Library;

        let dir = std::env::temp_dir().join(format!(
            "qomicex-extra-libs-{}-{:?}",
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
                {"name":"org.lwjgl:lwjgl:3.3.1","downloads":{"artifact":{"path":"org/lwjgl/lwjgl/3.3.1/lwjgl-3.3.1.jar","url":"https://example.invalid/a.jar","sha1":"","size":0}}},
                {"name":"org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64","downloads":{"artifact":{"path":"org/lwjgl/lwjgl-stb/3.3.1/lwjgl-stb-3.3.1-natives-linux-arm64.jar","url":"https://example.invalid/b.jar","sha1":"","size":0}}}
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
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            extra_libraries: Some(vec![
                lib("org.lwjgl:lwjgl:3.3.1"),
                lib("org.lwjgl:lwjgl-stb:3.3.1:natives-freebsd-arm64"),
            ]),
            ..Default::default()
        };

        let libs = executor.get_class_path(&options).unwrap();
        let names: Vec<&str> = libs.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "org.lwjgl:lwjgl:3.3.1",
                "org.lwjgl:lwjgl-stb:3.3.1:natives-linux-arm64",
                "org.lwjgl:lwjgl-stb:3.3.1:natives-freebsd-arm64",
            ]
        );
        assert!(libs[0].downloads.is_none(), "同名库应被 extra 覆盖");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 指定排除的坐标（`group:artifact`）整条移除，同坐标的其它版本 / classifier 一并移除。
    #[test]
    fn remove_libraries_drops_matching_coordinates() {
        use crate::models::version_metadata::Library;

        let dir = std::env::temp_dir().join(format!(
            "qomicex-remove-libs-{}-{:?}",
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
                {"name":"org.lwjgl:lwjgl-util:3.3.1","downloads":{"artifact":{"path":"org/lwjgl/lwjgl-util/3.3.1/lwjgl-util-3.3.1.jar","url":"https://example.invalid/u.jar","sha1":"","size":0}}},
                {"name":"org.lwjgl:lwjgl-util:3.3.1:natives-windows","downloads":{"artifact":{"path":"org/lwjgl/lwjgl-util/3.3.1/lwjgl-util-3.3.1-natives-windows.jar","url":"https://example.invalid/un.jar","sha1":"","size":0}}},
                {"name":"org.lwjgl:lwjgl:3.3.1","downloads":{"artifact":{"path":"org/lwjgl/lwjgl/3.3.1/lwjgl-3.3.1.jar","url":"https://example.invalid/a.jar","sha1":"","size":0}}}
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
        let options = crate::models::launch::LaunchOptions {
            version: "1.20.1".to_string(),
            extra_libraries: Some(vec![lib("org.lwjgl:lwjglx:3.3.3")]),
            remove_libraries: Some(vec!["org.lwjgl:lwjgl-util".to_string()]),
            ..Default::default()
        };

        let names: Vec<String> = executor
            .get_class_path(&options)
            .unwrap()
            .into_iter()
            .map(|l| l.name)
            .collect();
        assert_eq!(
            names,
            ["org.lwjgl:lwjgl:3.3.1", "org.lwjgl:lwjglx:3.3.3"],
            "lwjgl-util 的普通条目与 natives 分类器条目都应被移除"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
