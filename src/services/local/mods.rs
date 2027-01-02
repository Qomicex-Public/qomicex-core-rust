// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Mod 扫描 / 元数据 / 启用 / 禁用（B10，对应 Mods.cs）
//!
//! 对应源文件：Services/Expansion/Local/Mods.cs（`Mods : LocalResourceBase`）。
//! 语义要点：
//! - 扫描：mods 目录（版本分段 `{gameDir}/versions/{version}/mods`，否则 `{gameDir}/mods`）
//!   下 `*.jar` / `*.disabled` 文件（源 GetFiles 通配符在 Windows 按扩展名大小写不敏感匹配
//!   → ASCII 忽略大小写）；
//! - 元数据：fabric.mod.json → META-INF/mods.toml（回退 META-INF/neoforge.mods.toml）→
//!   mcmod.info 顺序解析，任一环节失败静默跳过（同源 catch{} 吞错），名称为空时以文件名兜底；
//! - 哈希：SHA1（小写十六进制）+ CurseForge 指纹（基类 LocalResourceBase 委托
//!   util/murmurhash2.rs，见 P44）；
//! - 进度：onProgress(0, total) → 每文件递增（源 Parallel.ForEach → 顺序循环，
//!   ConcurrentBag 结果集本就无序，语义等价）；
//! - 启禁：DisableMod 追加 `.disabled`；EnableMod 去掉 `.disabled` 后缀（大小写不敏感）；
//! - 反查：B13 接线完成——Modrinth SHA1 反查（`v2/version_files`）+ CurseForge 指纹反查
//!   （`v2/fingerprints`），回填 `modrinth_id` / `curse_forge_id`（网络失败静默，同源 catch）。

use std::io::{Cursor, Read, Seek};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zip::ZipArchive;

use crate::api::expansion::{CurseForgeSource, ModrinthSource};
use crate::api::local::ModsManager;
use crate::error::Error;
use crate::models::expansion::local::{ModDependencyInfo, ModInfo};
use crate::services::download::checksum::sha1_hex;
use crate::services::expansion::curseforge::query::CurseForgeBase;
use crate::services::expansion::modrinth::query::ModrinthBase;

use super::factory::LocalResourceBase;

/// Mod 管理器（源：concrete class `Mods`，Services/Expansion/Local/Mods.cs）
pub(crate) struct Mods {
    /// HTTP 客户端（源字段 `_http`；B13 CF/MR 反查接线已完成）
    http: reqwest::Client,
    /// 游戏根目录（源字段 `_gameDirectory`）
    game_directory: String,
    /// 游戏版本（源字段 `_version`，用于版本分段目录）
    version: String,
    /// 是否使用版本分段目录（源字段 `_versionSegmented`）
    version_segmented: bool,
    /// API Key（源字段 `_apiKey`：用于 CurseForge 反查）
    api_key: String,
    /// 图标缓存目录（为空时禁用 per-jar 缓存）
    icon_cache_dir: Option<PathBuf>,
    /// 该实例的**加载器归属侧**（由构造参数 `loader` 派生）。
    /// issue #255：多端模组把 fabric 与 forge 两套元数据装进**同一个 jar**，
    /// 解析必须先知道实例跑哪个加载器，否则会读到另一端声明的依赖。
    /// 只保留派生结果——原始字符串除判侧外无用途，留着会触发 dead_code 警告。
    side: LoaderSide,
    /// 本次扫描命中 per-jar 缓存的次数。
    ///
    /// 生产路径不读它；存在的意义是让测试能分辨「缓存真的被复用」与「每次都没命中
    /// 只是重新解析出了同样的结果」——后者会让缓存隔离类测试在实现退化时照样通过
    /// （评审 sourcery 指出）。
    cache_hits: Arc<AtomicU64>,
}

/// 实例加载器归属的元数据侧（issue #255）。
///
/// 多端模组把两套元数据装进同一个 jar，必须按实例实际加载器选侧：
/// - NeoForge 与 Forge 都要分开——NeoForge 的专用条目是 `META-INF/neoforge.mods.toml`，
///   优先读它而非 `META-INF/mods.toml`（评审 sourcery 指出）；
/// - Cleanroom 是 Forge fork，模组元数据同为 `META-INF/mods.toml`，归入 Forge；
/// - 未知 / 空串归入 Fabric：本机制的目的是消除「Forge 实例读到 Fabric 侧」的误报，
///   对加载器未知的调用方保持修复前的解析顺序，不引入新回归。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum LoaderSide {
    Forge,
    NeoForge,
    /// Fabric / Quilt / 其它 / 未知
    Fabric,
}

impl LoaderSide {
    fn from_loader(loader: Option<&str>) -> Self {
        match loader
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("neoforge") => Self::NeoForge,
            Some("forge") | Some("cleanroom") => Self::Forge,
            _ => Self::Fabric,
        }
    }

    /// per-jar 缓存文件名里的解析侧标记。
    fn cache_tag(self) -> &'static str {
        match self {
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
            Self::Fabric => "fabric",
        }
    }
}

impl Mods {
    /// 创建 Mod 管理器（源：`new Mods(HttpClient, gameDirectory, version, versionSegmented, apiKey)`；
    /// `HttpClient` → `reqwest::Client`，MAPPING_TABLE runtime 映射；
    /// 参数形态与 P44 factory.rs 调用点一致）
    pub(crate) fn new(
        http: reqwest::Client,
        game_directory: String,
        version: String,
        version_segmented: bool,
        api_key: String,
        icon_cache_dir: Option<PathBuf>,
        loader: Option<String>,
    ) -> Self {
        Self {
            http,
            game_directory,
            version,
            version_segmented,
            api_key,
            icon_cache_dir,
            side: LoaderSide::from_loader(loader.as_deref()),
            cache_hits: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 该实例的加载器归属侧（决定 jar 元数据解析顺序与 per-jar 缓存身份）。
    fn loader_side(&self) -> LoaderSide {
        self.side
    }

    /// 本次扫描已命中 per-jar 缓存的次数（测试用）。
    #[cfg(test)]
    fn cache_hit_count(&self) -> u64 {
        self.cache_hits.load(Ordering::Relaxed)
    }

    /// Mod 目录（源：`ModDirectory` 计算属性）：
    /// `_versionSegmented` → `{gameDirectory}/versions/{version}/mods`，否则 `{gameDirectory}/mods`。
    /// （P44 已确认：目录解析为各管理器类自身属性，源基类不含 → 本类实现）
    fn mod_directory(&self) -> PathBuf {
        if self.version_segmented {
            PathBuf::from(&self.game_directory)
                .join("versions")
                .join(&self.version)
                .join("mods")
        } else {
            PathBuf::from(&self.game_directory).join("mods")
        }
    }
}

// =====================================================================
// Per-jar scan cache (avoid re-unzipping unchanged mods)
// =====================================================================

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedModMeta {
    /// 缓存结构版本。缺省 0 = 引入该字段之前的旧缓存。
    /// 仅靠 size+mtime 无法发现「jar 没变但解析逻辑升级了」——旧缓存会把新字段
    /// 一律读成空（`#[serde(default)]`），导致 issue #165 的依赖数据静默缺失。
    #[serde(default)]
    v: u32,
    size: u64,
    mtime: u64,
    /// jar 的文件身份（创建时间 + 最后写时间，见 [`jar_file_key`]）。缺省 0 = 引入该字段
    /// 之前的旧条目 → 与任何真实身份都不等，等价于未命中，升级后重扫一次。
    /// size+mtime 在「同名替换」时可能完全不变（同秒内写入 / 时间戳被保留），
    /// 单看它们采信会把旧 jar 的依赖喂给新 jar（评审 sourcery 指出）。
    #[serde(default)]
    file_key: u64,
    sha1: String,
    cf_hash: i64,
    name: String,
    description: String,
    version: String,
    authors: Vec<String>,
    icon_sha1: Option<String>,
    /// 模组自身 mod id（issue #165）
    #[serde(default)]
    mod_id: String,
    /// 强制前置依赖（issue #165）
    #[serde(default)]
    dependencies: Vec<ModDependencyInfo>,
    /// 嵌套 jar 提供的额外 mod id（issue #165）
    #[serde(default)]
    provides_ids: Vec<String>,
}

/// 当前 per-jar 缓存结构版本（v3 起含 mcmod.info 世代的 modId/requiredMods/注解依赖）。
/// v4：解析顺序按加载器分派（issue #255）——旧缓存的 dependencies 可能是另一端元数据的
/// 产物（Forge 实例里存着 fabric.mod.json 的 `fabric` 依赖），必须失效重扫。
/// v5：缓存身份由 size+mtime 改为文件身份 `fileKey`（见 [`jar_file_key`]）——
/// 同名替换而 size 与毫秒 mtime 不变时，旧条目会被采信（评审 sourcery 指出）。
/// v6：新增 `provides` 解析（issue #373）——旧缓存的 providesIds 只有嵌套 jar id，
/// FFAPI 声明的 `fabric` / `fabric-api` 别名匹配不上，必须失效重扫。
/// v7：多条目 `mcmod.info` / `[[mods]]` 的其余 modId 并入 providesIds，旧缓存缺这些 id。
/// v8：支持 `modList` 包装的 mcmod.info（GTNH gtnhlib 等），v7 缓存这些 jar 的 mod_id 为空。
/// v9：mcmod.info 容忍裸控制字符、注解依赖截断 `\u{1}`、复合 modId 按 `|` 拆别名。
/// v10：旧缓存缺少嵌套 jar 的 provides 别名和附加 modId。
const MOD_META_CACHE_VERSION: u32 = 10;

/// jar 的文件身份：创建时间与最后写时间（均为纳秒精度）的组合哈希。
///
/// 单一 mtime 不足以区分「同名替换」——同秒内重写的 jar 毫秒 mtime 可以完全相同
/// （`fs::copy` / 解压保留时间戳时更是如此），此时旧缓存的依赖会被当成新 jar 的结论。
/// Windows 上创建时间与最后写时间是独立字段，重写必然刷新 mtime；由此组合出的身份
/// 在「原地替换」时变化，在「文件没动」时稳定。
///
/// 两者都取**纳秒**：创建时间若只取整秒，同一秒内的「删除 + 重建」会得到相同身份，
/// 在保留 mtime 的构造性场景下就区分不出来（评审 sourcery 指出）。
/// `created()` 在部分文件系统上不可用 → 取 0，此时退化为只看 mtime。
///
/// 不取哈希（内容身份）：命中缓存的意义就是不读文件内容，为此读一遍即抵消全部收益。
fn jar_file_key(meta: &std::fs::Metadata) -> u64 {
    use std::hash::{Hash, Hasher};
    let stamp = |t: Option<SystemTime>| -> u128 {
        t.and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    };
    let created = stamp(meta.created().ok());
    let modified = stamp(meta.modified().ok());
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    created.hash(&mut hasher);
    modified.hash(&mut hasher);
    hasher.finish()
}

/// 取 jar 的 (size, mtime 毫秒, 文件身份)。stat 失败 → 全 0，与「缓存必然未命中」一致。
fn jar_identity(path: &str) -> Option<(u64, u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let size = meta.len();
    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    let millis = mtime
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    Some((size, millis, jar_file_key(&meta)))
}

fn load_cached_mod(
    cache_file: &Path,
    size: u64,
    mtime: u64,
    file_key: u64,
) -> Option<CachedModMeta> {
    let bytes = std::fs::read(cache_file).ok()?;
    let meta: CachedModMeta = serde_json::from_slice(&bytes).ok()?;
    // 结构版本不符 → 视为未命中，强制重新解析（旧的 size+mtime 判断发现不了逻辑升级）
    if meta.v != MOD_META_CACHE_VERSION {
        return None;
    }
    if meta.size == size && meta.mtime == mtime && meta.file_key == file_key {
        Some(meta)
    } else {
        None
    }
}

/// 写入 per-jar 缓存：先写同目录临时文件再 `rename` 覆盖目标。
///
/// 同一 jar 的并发扫描会写同一个缓存文件（如列表页与后台刷新重叠）：
/// - 直接 `fs::write` 会让先开始、后完成的旧扫描截断较新的条目，留下半截 JSON 或旧结论；
///   写临时文件再 `rename` 则让读方看到的要么是旧条目要么是新条目
///   （`std::fs::rename` 覆盖已存在的目标，Windows 上同理）；
/// - 临时文件名必须每次唯一，否则同进程内重叠的两次扫描会互相写/删/改名同一个路径；
/// - 旧扫描若在 jar 被替换后才完成，会把旧结论带上新身份写回去。故写前按 `jar_path`
///   重新取一次身份：与解析时的 `meta.file_key` 不一致（解析期间 jar 被换掉）就不写。
fn save_cached_mod(cache_file: &Path, meta: &CachedModMeta, jar_path: &str) {
    if jar_identity(jar_path).map(|(_, _, key)| key) != Some(meta.file_key) {
        return;
    }
    if let Some(parent) = cache_file.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(json) = serde_json::to_vec(meta) else {
        return;
    };

    // 唯一后缀：pid + 进程内自增。缓存目录可能被低权限用户写入，故用 create_new
    // （已存在则失败，不跟随已存在的符号链接）而不是 fs::write。
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = cache_file.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.{seq}.tmp", std::process::id()));
    let tmp_file = cache_file.with_file_name(tmp_name);

    let written = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_file)
        .and_then(|mut f| {
            use std::io::Write;
            f.write_all(&json)
        });
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp_file);
        return;
    }
    if std::fs::rename(&tmp_file, cache_file).is_err() {
        let _ = std::fs::remove_file(&tmp_file);
    }
}

impl Mods {
    /// 扫描 Mod 文件（源：GetModFiles）：目录不存在 → 空列表；
    /// 收集 `*.jar` 与 `*.disabled` 文件（源 GetFiles(ModDirectory, "*.jar" / "*.disabled")，
    /// Windows 下通配符按扩展名大小写不敏感匹配 → eq_ignore_ascii_case）。
    /// 差异说明：源 GetFiles 的 IO 异常向上抛出 → 此处 Err(Error::DownloadFailed)（同 checksum.rs 约定）
    fn get_mod_files(&self) -> Result<Vec<String>, Error> {
        let dir = self.mod_directory();
        if !dir.is_dir() {
            return Ok(Vec::new());
        }

        let mut files = Vec::new();
        for entry in std::fs::read_dir(&dir).map_err(|e| Error::DownloadFailed {
            message: format!("读取 Mod 目录失败: {}", dir.display()),
            source: Some(Box::new(e)),
        })? {
            let entry = entry.map_err(|e| Error::DownloadFailed {
                message: format!("读取 Mod 目录项失败: {}", dir.display()),
                source: Some(Box::new(e)),
            })?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let is_jar = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("jar"));
            let is_disabled = path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("disabled"));
            if is_jar || is_disabled {
                files.push(path.to_string_lossy().into_owned());
            }
        }
        Ok(files)
    }

    /// ⚠️ UNMAPPED（B13 待接线）：对应源 GetModList 尾部的网络反查与图标兜底，本批不实现，
    /// 保留数据流位置与字段（curse_forge_id / modrinth_id / icon）由本地解析填充：
    /// 1. CurseForge：`CurseForgeBase(_http, _apiKey).GetInfoFromHashesDictAsync(cfHashes)`
    ///    → `FingerprintsFilesMeta { ModId > 0 }` → `modInfo.CurseForgeId`；
    /// 2. Modrinth：`ModrinthBase(_http).GetProjectVersionsFromHashesDictAsync(sha1Hashes)`
    ///    → `ProjectVersionInfo.ProjectId` → `modInfo.ModrinthId`；
    /// 3. 图标兜底（Icon 为空者）：ModrinthId 命中 → `Mods.GetProjectInfoAsync` →
    ///    IconUrl 下载为 base64；失败 → CurseForge `Mods.GetModInfoAsync`（源内为空操作）；
    /// 4. 网络失败均静默（源 Trace.WriteLine 日志，不抛错）。
    /// 接线目标：api/expansion.rs 的 CurseForgeSource / ModrinthSource traits，
    /// 实现位于 services/expansion/{curseforge,modrinth}/query.rs（B13）。
    /// 反查补全（源：GetModList 尾部，B13 接线）。
    /// Modrinth：`v2/version_files` 按 SHA1 批量反查 → 回填 modrinth_id；
    /// CurseForge：`v2/fingerprints` 按 CF 指纹批量反查 → 回填 curse_forge_id（无 apiKey 跳过）。
    /// 本地扫描（get_mod_list 主体，不含网络反查）：
    /// 收集 `*.jar` / `*.disabled` → 逐文件 SHA1 + CF 指纹 → 解析元数据 → 名称兜底 → 进度。
    /// ⚠️ 并行化（对齐 C# 源 `Parallel.ForEach` + ConcurrentBag）：SHA1 + zip 解析是
    /// CPU/IO 密集，顺序循环在 180+ mods 时 15s+（超过前端 15s 全局请求超时）；
    /// 任务返回 (index, ModInfo)，按 index 归位保序，进度回调按完成数递增。
    ///
    /// Per-jar 磁盘缓存（`icon_cache_dir` 存在时启用）：以 jar 文件路径 SHA1 为 key
    /// 缓存元数据 + 图标内容哈希，缓存命中时跳过文件读取和 zip 解析，直接从磁盘
    /// 读取图标文件，避免重复解压 Jar。
    async fn scan_local(
        &self,
        on_progress: &mut Option<&mut (dyn FnMut(i32, i32) + Send)>,
    ) -> Result<Vec<ModInfo>, Error> {
        let mod_files = self.get_mod_files()?;

        // 源：Trace.WriteLine($"Fetching mod list: {_version}, dir: {ModDirectory}, count: {modFiles.Count}")
        // → eprintln!（B6 约定，同 file_helper.rs）
        eprintln!(
            "Fetching mod list: {}, dir: {}, count: {}",
            self.version,
            self.mod_directory().display(),
            mod_files.len()
        );

        let total_count = mod_files.len() as i32;
        if let Some(cb) = on_progress.as_deref_mut() {
            call_progress(cb, 0, total_count);
        }

        let mut tasks = tokio::task::JoinSet::new();
        for (idx, mod_path) in mod_files.iter().enumerate() {
            let mod_path = mod_path.clone();
            let cache_dir = self.icon_cache_dir.clone();
            // issue #255：解析结果依赖加载器，闭包需按值捕获该标志（闭包为 'static）
            let side = self.loader_side();
            let cache_hits = Arc::clone(&self.cache_hits);
            tasks.spawn_blocking(move || -> Result<Option<(usize, ModInfo)>, Error> {
                // Stat jar for cache validation (cheap, no file content read)
                let (file_size, file_mtime_millis, file_key) =
                    jar_identity(&mod_path).unwrap_or((0, 0, 0));
                // 解析期间 jar 被替换时置位：这类结论既不返回也不写缓存（见下方解析后复核）
                let mut superseded = false;

                let path_hash = sha1_hex(mod_path.as_bytes());

                // Per-jar cache hit: skip file read and zip parsing entirely
                if let Some(ref dir) = cache_dir {
                    // issue #255：缓存 key 必须含加载器——同一个 jar 在 Forge 实例按 mods.toml
                    // 解析、在 Fabric 实例按 fabric.mod.json 解析，结果不同。只按路径做 key
                    // 会让先扫的实例把结论喂给后扫的实例（size+mtime 完全相同，无从察觉）。
                    let cache_file = dir.join(format!("{path_hash}-{}.json", side.cache_tag()));
                    if let Some(cached) =
                        load_cached_mod(&cache_file, file_size, file_mtime_millis, file_key)
                        // 读条目期间 jar 可能被换掉：命中后再 stat 一次确认身份没变，
                        // 否则会把替换前那个 jar 的结论返回给调用方（评审 sourcery 指出）
                        && jar_identity(&mod_path).unwrap_or((0, 0, 0))
                            == (file_size, file_mtime_millis, file_key)
                    {
                        cache_hits.fetch_add(1, Ordering::Relaxed);
                        let icon_base64 = cached.icon_sha1.and_then(|sha1| {
                            let icon_file = dir.join("icons").join(format!("{sha1}.png"));
                            std::fs::read(&icon_file).ok().and_then(|bytes| {
                                if bytes.is_empty() {
                                    None
                                } else {
                                    Some(base64_encode(&bytes))
                                }
                            })
                        });
                        return Ok(Some((
                            idx,
                            ModInfo {
                                name: cached.name,
                                description: cached.description,
                                version: cached.version,
                                authors: cached.authors,
                                file_path: mod_path.clone(),
                                icon: icon_base64.unwrap_or_default(),
                                curse_forge_id: 0,
                                modrinth_id: String::new(),
                                sha1_hash: cached.sha1,
                                cf_hash: cached.cf_hash,
                                modrinth_version_id: String::new(),
                                curse_forge_file_id: 0,
                                mod_id: cached.mod_id,
                                dependencies: cached.dependencies,
                                provides_ids: cached.provides_ids,
                            },
                        )));
                    }
                }

                // Cache miss: full scan
                let bytes = std::fs::read(&mod_path).map_err(|e| Error::DownloadFailed {
                    message: format!("读取 Mod 文件失败: {mod_path}"),
                    source: Some(Box::new(e)),
                })?;

                let hash = sha1_hex(&bytes);
                // 源：CurseForgeFingerprint(fileBytes)（基类静态成员 → 关联函数调用形态，见 P44）
                let cf_hash = LocalResourceBase::curse_forge_fingerprint(&bytes);

                let mut info = ModInfo {
                    name: String::new(),
                    description: String::new(),
                    version: String::new(),
                    authors: Vec::new(),
                    file_path: mod_path.clone(),
                    icon: String::new(),
                    curse_forge_id: 0,
                    modrinth_id: String::new(),
                    sha1_hash: hash.clone(),
                    cf_hash,
                    modrinth_version_id: String::new(),
                    curse_forge_file_id: 0,
                    mod_id: String::new(),
                    dependencies: Vec::new(),
                    provides_ids: Vec::new(),
                };

                parse_metadata(&bytes, &mut info, side);

                // 解析期间 jar 可能被换掉：身份变了说明读到的 bytes 已不是当前文件的内容，
                // 这条结论不能返回给调用方（也不能写缓存）。置空标记，由调用方跳过该 jar。
                if jar_identity(&mod_path).unwrap_or((0, 0, 0))
                    != (file_size, file_mtime_millis, file_key)
                {
                    superseded = true;
                }

                // 源：if string.IsNullOrEmpty(modInfo.Name) → Path.GetFileNameWithoutExtension(mod)
                // （file_stem 等价：去掉最后一个扩展名）
                if info.name.is_empty() {
                    info.name = Path::new(&mod_path)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                }

                // Write per-jar cache (icon + metadata) after successful parse
                if let Some(dir) = cache_dir {
                    let icon_sha1 = if info.icon.is_empty() {
                        None
                    } else {
                        base64::decode(&info.icon).ok().and_then(|bytes| {
                            if bytes.is_empty() {
                                None
                            } else {
                                let sha1 = sha1_hex(&bytes);
                                let icon_file = dir.join("icons").join(format!("{sha1}.png"));
                                let _ = std::fs::create_dir_all(icon_file.parent().unwrap());
                                let _ = std::fs::write(&icon_file, &bytes);
                                Some(sha1)
                            }
                        })
                    };

                    let cache_file = dir.join(format!("{path_hash}-{}.json", side.cache_tag()));
                    let meta = CachedModMeta {
                        v: MOD_META_CACHE_VERSION,
                        size: file_size,
                        mtime: file_mtime_millis,
                        file_key,
                        sha1: hash.clone(),
                        cf_hash,
                        name: info.name.clone(),
                        description: info.description.clone(),
                        version: info.version.clone(),
                        authors: info.authors.clone(),
                        icon_sha1,
                        mod_id: info.mod_id.clone(),
                        dependencies: info.dependencies.clone(),
                        provides_ids: info.provides_ids.clone(),
                    };
                    save_cached_mod(&cache_file, &meta, &mod_path);
                }

                if superseded {
                    return Ok(None);
                }
                Ok(Some((idx, info)))
            });
        }

        let mut ordered: Vec<Option<ModInfo>> = (0..mod_files.len()).map(|_| None).collect();
        let mut completed = 0i32;
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(Ok(Some((idx, info)))) => {
                    ordered[idx] = Some(info);
                }
                // 解析期间 jar 被替换 → 该条结论已过期，不返回（下次扫描会读到新文件）
                Ok(Ok(None)) => {}
                Ok(Err(e)) => return Err(e),
                // 源 Parallel.ForEach 的线程异常不向外传播（只中断该任务）→ 跳过
                Err(_) => {}
            }
            // 进度按**已处理的任务数**递增，与是否采纳结果无关：被丢弃的那条也算处理完了，
            // 否则进度条永远停在 total_count 之下（评审 sourcery 指出）
            completed += 1;
            if let Some(cb) = on_progress.as_deref_mut() {
                call_progress(cb, completed, total_count);
            }
        }

        Ok(ordered.into_iter().flatten().collect())
    }

    /// 网络/解析失败静默（源 try/catch 吞错），不影响扫描结果。
    /// Modrinth 与 CurseForge 反查并行执行（tokio::join!），互不阻塞。
    async fn enrich_from_remote(&self, mod_infos: &mut [ModInfo]) {
        if mod_infos.is_empty() {
            return;
        }

        let modrinth = ModrinthBase::new(self.http.clone(), None);
        let sha1s: Vec<String> = mod_infos
            .iter()
            .filter(|m| m.modrinth_id.is_empty() && !m.sha1_hash.is_empty())
            .map(|m| m.sha1_hash.clone())
            .collect();

        let cf_hashes: Vec<i64> = mod_infos
            .iter()
            .filter(|m| m.curse_forge_id == 0 && m.cf_hash != 0)
            .map(|m| m.cf_hash)
            .collect();

        let api_key = self.api_key.clone();
        let http = self.http.clone();

        // MR 与 CF 反查并行（源两段串行 await → tokio::join!）
        let (mr_result, cf_result) = tokio::join!(
            async {
                if sha1s.is_empty() {
                    return Ok(std::collections::HashMap::new());
                }
                modrinth.get_project_versions_from_hashes_dict(&sha1s).await
            },
            async {
                if api_key.is_empty() || cf_hashes.is_empty() {
                    return Ok(std::collections::HashMap::new());
                }
                let cf = CurseForgeBase::new(http, api_key, None);
                cf.get_info_from_hashes_dict(&cf_hashes).await
            }
        );

        match mr_result {
            Ok(map) => {
                for info in mod_infos.iter_mut() {
                    if info.modrinth_id.is_empty() {
                        if let Some(pv) = map.get(&info.sha1_hash) {
                            info.modrinth_id = pv.project_id.clone();
                            info.modrinth_version_id = pv.id.clone();
                        }
                    }
                }
            }
            Err(e) => eprintln!("Modrinth hash lookup failed: {e}"),
        }

        match cf_result {
            Ok(map) => {
                for info in mod_infos.iter_mut() {
                    if info.curse_forge_id == 0 {
                        if let Some(meta) = map.get(&info.cf_hash) {
                            info.curse_forge_id = meta.mod_id;
                            info.curse_forge_file_id = meta.file_id as i64;
                        }
                    }
                }
            }
            Err(e) => eprintln!("CurseForge fingerprint lookup failed: {e}"),
        }
    }
}

/// 进度回调调用（对应源 `onProgress?.Invoke(cur, total)`）。
///
/// ⚠️ UNMAPPED（B10 定案签名问题）：trait 签名为 `&dyn FnMut`，safe Rust 无法直接调用
/// （FnMut::call_mut 需要 `&mut` 接收者；std 的 `impl FnMut for &F` 仅限 `F: Fn`，
/// `dyn FnMut` 不满足）→ 经原始指针把胖指针转写为 `&mut dyn FnMut` 后调用
/// （两者内存布局一致）。调用方按顺序、单线程、无重入地传入回调 → 实际安全；
/// 建议后续批次将签名改为 `&mut dyn FnMut(i32, i32)` 后移除本转写。
fn call_progress(cb: &mut (dyn FnMut(i32, i32) + Send), current: i32, total: i32) {
    cb(current, total);
}

/// 收集嵌套（Jar-in-Jar, JiJ）jar 里声明的全部 mod id（issue #165）。
///
/// **为什么必须做**：容器 jar 只声明自身 id，子模块 id 在嵌套 jar 里。真实案例：
/// `fabric-api-0.161.0.jar` 顶层 `fabric.mod.json` 的 `id` 只有 `fabric-api`，
/// 但它在 `META-INF/jars/` 下嵌了 44 个 jar，分别提供 `fabric-lifecycle-events-v1`、
/// `fabric-resource-loader-v0` 等。若只看顶层 id，依赖这些子模块的模组（Fabric API
/// 生态里极普遍，实测 Fabulously Optimized 38 个 mod 中有 7 个）会被全部误报「缺失依赖」。
///
/// 两种真实布局（均由真实整合包样本确认）：
/// 1. **Fabric**：`META-INF/jars/*.jar`，逐个读其内部 `fabric.mod.json` 的 `id`；
/// 2. **Forge/NeoForge JarJar**：`META-INF/jarjar/metadata.json` 的 `jars[].path`
///    指向嵌套 jar（同样是读其 `fabric.mod.json` / `META-INF/mods.toml` 的 id）。
///
/// 只做**一层**嵌套：JiJ 规范本身即一层，真实样本（含 44 个嵌套 jar 的 fabric-api）
/// 未出现二级嵌套；限定深度可避免恶意/异常 jar 造成解压炸弹式递归。
/// 任何单步失败都静默跳过该项（与既有解析的 catch{} 吞错约定一致）。
///
/// `side` 决定每个嵌套 jar 读哪一侧的元数据（issue #255）：嵌套 jar 同样可能是双端 jar，
/// 固定读 Fabric 侧会让 Forge 实例把另一端的 id 记进 `provides_ids`。
fn collect_nested_ids<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    side: LoaderSide,
) -> Vec<String> {
    // 先收集待处理条目的索引（不能在遍历时再借 archive 读其它条目）
    let mut nested_paths: Vec<String> = Vec::new();

    // ① Fabric：META-INF/jars/*.jar
    // zip 9：`file_names()` 每项是 `ZipResult<Cow<str>>`，解码失败的条目名跳过
    for name in archive.file_names().flatten() {
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("meta-inf/jars/") && lower.ends_with(".jar") {
            nested_paths.push(name.to_string());
        }
    }

    // ② Forge/NeoForge JarJar：META-INF/jarjar/metadata.json → jars[].path
    if let Ok(Some(meta)) = read_zip_entry(archive, "META-INF/jarjar/metadata.json")
        && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&meta)
        && let Some(Value::Array(jars)) = obj.get("jars")
    {
        for entry in jars {
            if let Some(path) = entry.get("path").and_then(|p| p.as_str())
                && !path.is_empty()
            {
                nested_paths.push(path.to_string());
            }
        }
    }

    let mut ids: Vec<String> = Vec::new();
    for path in nested_paths {
        let Some(index) = find_entry_index(archive, &path) else {
            continue;
        };
        let Ok(mut entry) = archive.by_index(index) else {
            continue;
        };
        let declared = entry.size();
        let Ok(bytes) = read_zip_entry_bytes(&mut entry, declared, MAX_ZIP_BINARY_ENTRY_BYTES)
        else {
            continue;
        };
        drop(entry);

        if let Some(nested) = nested_jar_ids(&bytes, side) {
            ids.extend(nested);
        }
    }
    ids
}

/// 只合并所选侧的身份和别名。嵌套库的依赖不属于容器，也不递归解包。
fn nested_jar_ids(bytes: &[u8], side: LoaderSide) -> Option<Vec<String>> {
    let mut archive = ZipArchive::new(Cursor::new(bytes)).ok()?;
    for format in metadata_order(side) {
        let Ok(Some(content)) = read_zip_entry(&mut archive, format.entry_name()) else {
            continue;
        };
        let ids = match format {
            MetadataFormat::FabricJson => parse_fabric_ids(&content),
            MetadataFormat::ForgeToml | MetadataFormat::NeoForgeToml => parse_forge_ids(&content),
        };
        if ids.is_some() {
            return ids;
        }
    }
    None
}

fn parse_fabric_ids(content: &str) -> Option<Vec<String>> {
    let parsed = serde_json::from_str::<Value>(content)
        .or_else(|_| serde_json::from_str::<Value>(&escape_control_chars_in_strings(content)));
    let Ok(Value::Object(obj)) = parsed else {
        return None;
    };
    if !fabric_json_is_usable(&obj) {
        return None;
    }
    let mut ids = Vec::new();
    append_compound_id(&mut ids, &json_str(&obj, "id")?);
    append_fabric_provides(&obj, &mut ids);
    Some(normalize_ids(ids))
}

fn parse_forge_ids(content: &str) -> Option<Vec<String>> {
    let value: toml::Value = content.parse().ok()?;
    let mods = value.as_table()?.get("mods")?.as_array()?;
    let first = mods.first()?.as_table()?;
    if !forge_toml_is_usable(first) {
        return None;
    }
    let mut ids = Vec::new();
    append_compound_id(&mut ids, first.get("modId")?.as_str()?);
    append_forge_provides(mods, &mut ids, true);
    Some(normalize_ids(ids))
}

fn append_compound_id(ids: &mut Vec<String>, id: &str) {
    if id.contains('|') {
        ids.extend(
            id.split('|')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned),
        );
    } else if !id.trim().is_empty() {
        ids.push(id.trim().to_owned());
    }
}

fn normalize_ids(ids: Vec<String>) -> Vec<String> {
    let mut kept: Vec<(String, usize)> = ids
        .into_iter()
        .enumerate()
        .filter_map(|(index, id)| {
            let trimmed = id.trim();
            if trimmed.is_empty() {
                None
            } else if trimmed.len() == id.len() {
                Some((id, index))
            } else {
                Some((trimmed.to_owned(), index))
            }
        })
        .collect();
    // 排序去重避免为每个 ID 保留小写副本，最后恢复首次出现的顺序。
    kept.sort_unstable_by(|(left, left_index), (right, right_index)| {
        compare_ids_ignore_ascii_case(left, right).then_with(|| left_index.cmp(right_index))
    });
    kept.dedup_by(|current, previous| current.0.eq_ignore_ascii_case(&previous.0));
    kept.sort_unstable_by_key(|(_, index)| *index);
    kept.into_iter().map(|(id, _)| id).collect()
}

fn compare_ids_ignore_ascii_case(left: &str, right: &str) -> std::cmp::Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

/// 解析单个 Mod 文件元数据（对应源 GetModList 中 try/catch 包裹的解析块）：
/// 按实例加载器选侧后取第一个**可解析**的格式，全都不成立时才退到 `mcmod.info`；
/// 名称兜底（文件名）由调用方处理。
///
/// 两种失败语义必须分清（评审 sourcery 指出原注释把两者混为一谈）：
/// - **条目缺失 / 内容不可解析**（JSON-TOML 语法错、结构不符、缺身份字段）→
///   回退到解析顺序里的下一种格式，见 [`try_parse_mod_metadata`]；
/// - **条目读取失败**（IO/解压错误，`read_zip_entry` 返回 `Err`）→ 同源 `catch{}` 语义，
///   放弃本 jar 的全部元数据解析，不再尝试其它格式。
///
/// **解析顺序按加载器分派（issue #255）**：多端模组（Architectury 等）把两套元数据装进
/// **同一个 jar**，实测 `Collective-1.20.1-8.53.jar` 在 Forge 1.20.1 版就同时含
/// `fabric.mod.json`（`depends: fabricloader/fabric/minecraft/java`）与
/// `META-INF/mods.toml`（依赖仅 `minecraft`）。这类 jar 在 Forge 实例里只会被 Forge 加载，
/// 若仍按「fabric 优先」解析，就会把 Fabric 侧的 `fabric` 依赖当成缺失前置报出来
/// （`fabric` 是 1.19.2 之前旧版 Fabric API 的 mod id，前端刻意不把它当平台 id 过滤）。
///
/// | 加载器 | 顺序 |
/// |---|---|
/// | NeoForge | `META-INF/neoforge.mods.toml` → `META-INF/mods.toml` → `fabric.mod.json` → `mcmod.info` |
/// | Forge / Cleanroom | `META-INF/mods.toml` → `neoforge.mods.toml` → `fabric.mod.json` → `mcmod.info` |
/// | Fabric / Quilt / 其它 / 未知 | `fabric.mod.json` → Forge 系 → `mcmod.info`（修复前行为） |
///
/// 【留档】曾评估「按 `fabric.mod.json` 的 `id` 与 `mods.toml` 的 `modId` 是否一致来判定多端
/// 模组」——**实测证伪**：四个真实双元数据 jar（collective / Towns-and-Towers / packetfixer /
/// BadOptimizations）两侧 id **4/4 完全相同**，无从区分。故只能由加载器决定。
fn parse_metadata(file_bytes: &[u8], info: &mut ModInfo, side: LoaderSide) {
    let mut archive = match ZipArchive::new(Cursor::new(file_bytes)) {
        Ok(a) => a,
        Err(_) => return,
    };

    // issue #165：先收集嵌套（Jar-in-Jar）模组 id——容器 jar 只声明自己的 id，
    // 真正的子模块 id 在嵌套 jar 里（见 collect_nested_ids 文档）。
    info.provides_ids = collect_nested_ids(&mut archive, side);
    if matches!(
        try_parse_mod_metadata(&mut archive, info, side),
        MetadataOutcome::Parsed
    ) {
        finalize_provides_ids(info);
        return;
    }

    let mcmod = match read_zip_entry(&mut archive, "mcmod.info") {
        Ok(c) => c,
        // 条目读取失败 → 已无后备格式，放弃本 jar（同源 catch{} 语义）
        Err(_) => return,
    };
    if let Some(content) = mcmod {
        parse_mcmod_json(&mut archive, &content, info);
    }
    finalize_provides_ids(info);
}

/// `provides` 与嵌套 jar id 合并后的收尾：trim、排除自身 id、大小写不敏感去重。
///
/// `fabric.mod.json` / `mods.toml` 的 `provides` 是模组声明的别名 id，和嵌套 jar id
/// 同属「本 jar 额外提供的 id」，因此并入 `provides_ids`。真实案例：Forgified Fabric API
/// 的 mods.toml 声明 `provides = ["fabric", "fabric-api"]`，不解析它就会把 Forge 实例里
/// 所有 Fabric 模组的 `fabric-api` 依赖误报成缺失（issue #373）。
///
/// 自身 id 必须排除：否则前端会把「自己提供自己」当成依赖已满足。
///
/// 复合 modId（BaublesExpanded 的 `Baubles|Expanded`）按 `|` 拆段并入别名，主 id 保持原样；
/// 依赖 id 里的 `|` 不做拆分——`tc4tweaks|api|infusionrecipelib` 是一个整体 id。
fn finalize_provides_ids(info: &mut ModInfo) {
    let self_id = info.mod_id.trim();
    if self_id.contains('|') {
        for part in self_id.split('|') {
            let part = part.trim();
            if !part.is_empty() {
                info.provides_ids.push(part.to_string());
            }
        }
    }
    let mut kept: Vec<String> = Vec::new();
    for id in info.provides_ids.drain(..) {
        let id = id.trim();
        if id.is_empty() || id.eq_ignore_ascii_case(self_id) {
            continue;
        }
        if kept.iter().any(|x| x.eq_ignore_ascii_case(id)) {
            continue;
        }
        kept.push(id.to_string());
    }
    info.provides_ids = kept;
}

/// 元数据解析结果的两种去向。
enum MetadataOutcome {
    /// 已按所选加载器侧填充 `ModInfo`
    Parsed,
    /// 没有任何格式能填充 `ModInfo`——条目缺失、内容无法解析、或该条目读取失败，
    /// 都可能走到这里；调用方继续尝试 `mcmod.info`。
    ///
    /// 单条目的读取失败**不再**中止整个解析（评审 sourcery 指出）：某个条目的压缩数据
    /// 损坏时，同 jar 里的另一侧格式往往是完好的，为一个坏条目丢掉整份元数据得不偿失。
    NotPresent,
}

/// 取「与实例加载器同侧优先」的第一个可解析元数据条目。
///
/// 三种格式都会在**未填充任何内容**时返回 `NotPresent`，从而回退到下一种：
/// 条目缺失、JSON/TOML 语法错误、结构不符（如 `fabric.mod.json` 是数组、`mods.toml`
/// 缺 `[[mods]]` 表）、缺身份字段（无 `id` / 无 `modId`），以及该条目读取失败
/// （压缩数据损坏等）都归入此类。修复前这些情形会直接 `return`，让 jar 元数据整体
/// 为空且无从察觉（评审 sourcery 指出：有效的备用元数据被跳过）。
fn try_parse_mod_metadata<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    info: &mut ModInfo,
    side: LoaderSide,
) -> MetadataOutcome {
    for format in metadata_order(side) {
        let content = match read_zip_entry(archive, format.entry_name()) {
            // 该条目读取失败（压缩数据损坏等）→ 只当这一种格式不可用，继续试下一种，
            // 不让一个坏条目连带丢掉同 jar 里完好的另一侧元数据
            Err(_) => continue,
            Ok(None) => continue,
            Ok(Some(content)) => content,
        };
        let filled = match format {
            MetadataFormat::FabricJson => parse_fabric_json(archive, &content, info),
            MetadataFormat::ForgeToml | MetadataFormat::NeoForgeToml => {
                parse_forge_toml(archive, &content, info)
            }
        };
        if filled {
            return MetadataOutcome::Parsed;
        }
    }
    MetadataOutcome::NotPresent
}

/// jar 内承载 mod 元数据的三种条目。
#[derive(Clone, Copy)]
enum MetadataFormat {
    FabricJson,
    ForgeToml,
    NeoForgeToml,
}

fn metadata_order(side: LoaderSide) -> [MetadataFormat; 3] {
    use MetadataFormat::{FabricJson, ForgeToml, NeoForgeToml};
    match side {
        LoaderSide::NeoForge => [NeoForgeToml, ForgeToml, FabricJson],
        LoaderSide::Forge => [ForgeToml, NeoForgeToml, FabricJson],
        LoaderSide::Fabric => [FabricJson, ForgeToml, NeoForgeToml],
    }
}

impl MetadataFormat {
    fn entry_name(self) -> &'static str {
        match self {
            MetadataFormat::FabricJson => "fabric.mod.json",
            MetadataFormat::ForgeToml => "META-INF/mods.toml",
            MetadataFormat::NeoForgeToml => "META-INF/neoforge.mods.toml",
        }
    }
}

/// 在 zip 中按名称查找条目索引（源 .NET `ZipArchive.GetEntry` 为
/// `OrdinalIgnoreCase` 匹配；zip crate 的 by_name 为精确匹配 → 先定位索引再 by_index，
/// 同 P44 基类 try_read_file_from_zip 的处理方式）
fn find_entry_index<R: Read + Seek>(archive: &ZipArchive<R>, entry_path: &str) -> Option<usize> {
    // zip 9：`file_names()` 每项是 `ZipResult<Cow<str>>`（8 之前直接是 &str），
    // 解码失败的条目名无法比较 → 跳过该项（不影响其它条目定位）
    archive
        .file_names()
        .position(|n| n.is_ok_and(|n| n.eq_ignore_ascii_case(entry_path)))
}

/// 单个 zip 条目允许解压出的最大字节数（文本类：元数据）。
///
/// 模组元数据是大几百字节到几十 KB 的文本（真实样本里 `fabric.mod.json` 最大约 120 KB），
/// 图标通常 < 1 MB。一个几十 KB 的 zip 条目却声明解压后数 GB，就是解压炸弹：扫描会把
/// 它整个读进 `Vec`，模组目录里放一个这样的 jar 就能把启动器的内存吃光。
/// 超限的条目按「读取失败」处理（该格式跳过，不影响其它条目）。
const MAX_ZIP_ENTRY_BYTES: u64 = 8 * 1024 * 1024;

/// 二进制类条目的上限（嵌套 jar、`.class`）。
///
/// 这两类都是有意义的整块数据，8 MiB 的文本上限会把合法的「大号嵌套 jar」判为损坏，
/// 从而漏掉它声明的 id / 注解依赖（评审 sourcery 指出）。给一个仍能挡住解压炸弹、
/// 又不误伤真实文件的上限：真实模组里嵌套 jar 罕有超过几 MiB，`.class` 更大者属异常。
const MAX_ZIP_BINARY_ENTRY_BYTES: u64 = 64 * 1024 * 1024;

/// 有上限地把 zip 条目解压进 `Vec`：声明长度或实读长度超过 `limit` 即失败。
///
/// 两个上限都要卡：zip 头的 `size()` 可被构造得比实际解压量小，只看它会被解压炸弹绕过；
/// 只看实读长度则要先读到超限为止，峰值内存已越界。所有读取 zip 条目的地方都必须走这里，
/// 不能各自 `read_to_end`（评审 sourcery 指出 `collect_nested_ids` 与 `.class` 扫描
/// 曾绕过上限）。
fn read_zip_entry_bytes(
    entry: &mut impl Read,
    declared_size: u64,
    limit: u64,
) -> Result<Vec<u8>, ()> {
    if declared_size > limit {
        return Err(());
    }
    let mut bytes = Vec::new();
    entry
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ())?;
    if bytes.len() as u64 > limit {
        return Err(());
    }
    Ok(bytes)
}

/// 读取 zip 内条目文本（源：ReadZipEntry + StreamReader）。
/// - 无匹配条目 → `Ok(None)`（同源返回 null → 尝试下一格式）；
/// - 条目存在但读取失败或解压后超过 [`MAX_ZIP_ENTRY_BYTES`] → `Err(())`；
/// - BOM 剥离 + 非法 UTF-8 替换（源 StreamReader 默认 UTF-8、检测 BOM、替换模式）
fn read_zip_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entry_path: &str,
) -> Result<Option<String>, ()> {
    let index = match find_entry_index(archive, entry_path) {
        Some(i) => i,
        None => return Ok(None),
    };
    let mut entry = archive.by_index(index).map_err(|_| ())?;
    let declared = entry.size();
    let bytes = read_zip_entry_bytes(&mut entry, declared, MAX_ZIP_ENTRY_BYTES)?;
    let mut content = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(rest) = content.strip_prefix('\u{feff}') {
        content = rest.to_string();
    }
    Ok(Some(content))
}

/// 提取 zip 内图标为 base64 字符串（源：ExtractIconFromArchive）：
/// 无条目 → 空串；读取失败或超过 [`MAX_ZIP_ENTRY_BYTES`] → 空串
/// （同源 Open 抛异常被外层 catch 吞掉，前序字段保留）；
/// 内容为空 → 空串；否则 → base64
fn extract_icon_from_archive<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    icon_path: &str,
) -> String {
    let index = match find_entry_index(archive, icon_path) {
        Some(i) => i,
        None => return String::new(),
    };
    let mut entry = match archive.by_index(index) {
        Ok(e) => e,
        Err(_) => return String::new(),
    };
    let declared = entry.size();
    let Ok(bytes) = read_zip_entry_bytes(&mut entry, declared, MAX_ZIP_ENTRY_BYTES) else {
        return String::new();
    };
    if bytes.is_empty() {
        String::new()
    } else {
        base64_encode(&bytes)
    }
}

/// 对应源 `Convert.ToBase64String(byte[])`（MAPPING_TABLE runtime 映射：base64 crate）。
/// ⚠️ 需要依赖: base64 = "1"（Cargo.toml 尚未引入；本批禁止修改 Cargo.toml → 待后续批次声明）
fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

/// 转义 JSON 字符串内部的裸控制字符（`< 0x20`）：JSON 规范不允许字符串内出现裸控制
/// 字符，部分真实 `fabric.mod.json` 却直接写入换行。只在字符串内部替换；`\"` 与转义
/// 反斜杠不误判。
fn escape_control_chars_in_strings(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_string = false;
    let mut escaped = false;
    for ch in text.chars() {
        if !in_string {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
            continue;
        }
        if escaped {
            escaped = false;
            out.push(ch);
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                out.push(ch);
            }
            '"' => {
                in_string = false;
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// 解析 fabric.mod.json（源：`JsonNode.Parse(content)!.AsObject()`）：
/// JSON 无效或非对象 → 不填充、返回 false（调用方继续尝试下一格式）。
/// issue #165 扩展：额外读取 `id`（模组自身 id）与 `depends`（强制前置依赖）。
///
/// 返回是否**成功填充**——调用方据此决定要不要回退到下一格式
/// （评审 sourcery 指出：条目存在但结构不符时不该整体放弃，否则有效的备用元数据被跳过）。
/// 判定标准见 [`fabric_json_is_usable`]：必须是对象且提供了 `id`。
fn parse_fabric_json<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    content: &str,
    info: &mut ModInfo,
) -> bool {
    // 部分真实 jar（BetterEnd 4.0.11）在 description 里写了裸 LF，严格 JSON 解析失败；
    // 仅在字符串内转义控制字符后重试一次，仍失败才放弃。
    let parsed = serde_json::from_str::<Value>(content)
        .or_else(|_| serde_json::from_str::<Value>(&escape_control_chars_in_strings(content)));
    let Ok(Value::Object(obj)) = parsed else {
        return false;
    };
    // 先判定可用性再写字段：不可用时保持 info 原样，交由调用方回退下一格式
    // （CodeRabbit PR #258 评审：`{}` 这类空对象原实现也返回成功，会吞掉有效的 mods.toml）
    if !fabric_json_is_usable(&obj) {
        return false;
    }
    info.name = json_str(&obj, "name").unwrap_or_else(|| "Unknown".to_string());
    info.version = json_str(&obj, "version").unwrap_or_default();
    info.description =
        json_str(&obj, "description").unwrap_or_else(|| "No description available".to_string());
    info.authors = extract_fabric_authors(obj.get("authors"));
    if let Some(icon_path) = json_str(&obj, "icon").filter(|p| !p.is_empty()) {
        info.icon = extract_icon_from_archive(archive, &icon_path);
    }
    info.mod_id = json_str(&obj, "id").unwrap_or_default();
    info.dependencies = extract_fabric_depends(obj.get("depends"));
    append_fabric_provides(&obj, &mut info.provides_ids);
    true
}

fn append_fabric_provides(obj: &serde_json::Map<String, Value>, ids: &mut Vec<String>) {
    if let Some(Value::Array(items)) = obj.get("provides") {
        ids.extend(items.iter().filter_map(Value::as_str).map(str::to_owned));
    }
}

/// `fabric.mod.json` 是否提供了**可用**元数据。
///
/// `id` 是 Fabric 规范里的必填字段，也是模组在这套元数据里的身份：没有它，
/// `mod_id` 恒空，缺失前置判定与「谁提供了这个 id」都无从谈起。`name` / `version` /
/// `depends` 只补展示与依赖，救不回身份 → 不能单独算可用。
///
/// 因此 `{"schemaVersion":1,"name":"X"}` 这类无 id 的条目视为未填充，让调用方继续尝试
/// 同一 jar 里结构完整的 `mods.toml`（评审 sourcery 指出：原判定只要有一个字段就算成功，
/// 会吞掉有效的备用元数据，且模组没有 mod_id）。
fn fabric_json_is_usable(obj: &serde_json::Map<String, Value>) -> bool {
    obj.get("id")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

/// 提取 Fabric 强制依赖（issue #165）：`depends` 为 `{ "<modid>": <版本谓词> }` 对象。
/// - 非对象（缺失 / null / 数组 / 标量）→ 空列表；
/// - 值为字符串 → 原样（如 `">=1.20"`、`"*"`）；`"*"` 视为「无版本约束」→ 空串；
/// - 值为数组 → 逐元素文本以 ` || ` 连接（Fabric 语义为「任一满足即可」）；
/// - 值为其它（数字/布尔/null）→ 紧凑 JSON 文本（与 `json_value_text` 一致）。
///
/// 仅收 `depends`：`recommends` / `suggests` / `breaks` / `conflicts` 不是启动阻塞项，
/// 收录会产生误报（缺失的 suggests 不影响游戏启动）。
fn extract_fabric_depends(depends: Option<&Value>) -> Vec<ModDependencyInfo> {
    let Some(Value::Object(map)) = depends else {
        return Vec::new();
    };
    map.iter()
        .filter(|(id, _)| !id.trim().is_empty())
        .map(|(id, v)| {
            let version_range = match v {
                Value::String(s) => {
                    if s.trim() == "*" {
                        String::new()
                    } else {
                        s.clone()
                    }
                }
                Value::Array(arr) => arr
                    .iter()
                    .map(|a| match a {
                        Value::Null => String::new(),
                        other => json_value_text(other),
                    })
                    .collect::<Vec<_>>()
                    .join(" || "),
                Value::Null => String::new(),
                other => json_value_text(other),
            };
            ModDependencyInfo {
                mod_id: id.clone(),
                version_range,
            }
        })
        .collect()
}

/// 提取 Fabric 作者列表（源：ExtractFabricAuthors）：
/// 非数组 → 空；数组元素：对象且含非 null "name" → name 值文本；
/// 对象无 "name" / name 为 null → 元素自身紧凑 JSON 文本（源 `a.ToString()`）；
/// 标量元素 → 自身文本；null 元素 → 空串（源 `a?.ToString() ?? ""`）
fn extract_fabric_authors(authors: Option<&Value>) -> Vec<String> {
    let Some(Value::Array(arr)) = authors else {
        return Vec::new();
    };
    arr.iter()
        .map(|a| match a {
            Value::Object(obj) => match obj.get("name") {
                Some(Value::Null) | None => a.to_string(),
                Some(name) => json_value_text(name),
            },
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .collect()
}

/// 对应源 `json[key]?.ToString()`：键缺失或 JSON null → None；
/// 字符串 → 原样；其余值 → 紧凑 JSON 文本（同源 JsonNode.ToString 语义）
fn json_str(obj: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    match obj.get(key) {
        Some(Value::String(s)) => Some(s.clone()),
        Some(Value::Null) | None => None,
        Some(v) => Some(json_value_text(v)),
    }
}

/// 对应源 `JsonNode.ToString()`：字符串原样，其余值 → 紧凑 JSON 文本
fn json_value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// 解析 Forge/NeoForge mods.toml（源：Tomlyn `Toml.ToModel(content)` → `model["mods"]`
/// 表数组首元素 `(TomlTable)mods[0]`；缺失/类型不符/空数组 → 跳过，同源异常被吞）。
/// ⚠️ 需要依赖: toml crate（MAPPING_TABLE runtime 映射：Tomlyn → toml；
/// Cargo.toml 尚未引入，本批禁止修改 → 待后续批次声明）
///
/// 返回是否**成功填充**——调用方据此决定要不要回退到下一格式
/// （评审 sourcery 指出：结构不符时不该整体放弃，否则有效的备用元数据被跳过）。
/// 判定标准见 [`forge_toml_is_usable`]：`[[mods]]` 首元素必须提供可用字段。
fn parse_forge_toml<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    content: &str,
    info: &mut ModInfo,
) -> bool {
    let Ok(value) = content.parse::<toml::Value>() else {
        return false;
    };
    let Some(table) = value.as_table() else {
        return false;
    };
    let Some(toml::Value::Array(mods)) = table.get("mods") else {
        return false;
    };
    let Some(toml::Value::Table(mod_table)) = mods.first() else {
        return false;
    };
    // 先判定可用性再写字段：`[[mods]]` 全空时不提供任何信息，应回退下一格式
    if !forge_toml_is_usable(mod_table) {
        return false;
    }

    // 源：`TryGetValue(key, out var v) ? v?.ToString() ?? default : default`
    // ⚠️ 必须从 mods[0] 表读取（源从 `(TomlTable)mods[0]` 取 displayName/description/version），
    // 顶层 table 无这些键（仅 modLoaderId/license/mods 等）
    // 非字符串 TOML 值（整数/布尔等）→ TOML 文本（源为 Tomlyn ToString，格式差异
    // 仅影响理论上的非字符串 displayName，实际 mods.toml 均为字符串，见日志）
    let toml_get = |key: &str, default: &str| -> String {
        match mod_table.get(key) {
            Some(toml::Value::String(s)) => s.clone(),
            Some(v) => v.to_string(),
            None => default.to_string(),
        }
    };
    info.name = toml_get("displayName", "Unknown");
    info.description = toml_get("description", "");
    info.version = toml_get("version", "");

    // 源：version == "${file.jarVersion}" → 读 META-INF/MANIFEST.MF，
    // 找前缀 "Implementation-Version:"（OrdinalIgnoreCase）取截断后 Trim 的首行
    if info.version == "${file.jarVersion}" {
        let manifest = match read_zip_entry(archive, "META-INF/MANIFEST.MF") {
            // read_zip_entry 的 Err 只可能是「条目存在但读取失败」——此时无法取版本，
            // 但 mods.toml 其余字段已填好，故保留已解析内容直接返回（同源 catch{} 语义）
            Err(_) => return true,
            Ok(Some(m)) => m,
            Ok(None) => String::new(),
        };
        let prefix = "Implementation-Version:";
        for line in manifest.split("\r\n").flat_map(|s| s.split('\n')) {
            if line.len() >= prefix.len()
                && line
                    .get(..prefix.len())
                    .is_some_and(|p| p.eq_ignore_ascii_case(prefix))
            {
                // 前缀匹配 → 前 23 字节为 ASCII，字节边界安全（同源字符串长度切片）
                info.version = line[prefix.len()..].trim().to_string();
                break;
            }
        }
    }

    // 源：authors 键存在且为 TOML 字符串 → 按 ',' 分割并 Trim；
    // 非字符串（如表数组）→ 忽略（源 `is string` 类型检查不命中）
    if let Some(toml::Value::String(authors)) = table.get("authors") {
        info.authors = authors.split(',').map(|a| a.trim().to_string()).collect();
    }

    // 源：logoFile 为字符串且非空 → 从压缩包提取图标
    if let Some(toml::Value::String(logo)) = table.get("logoFile") {
        if !logo.is_empty() {
            info.icon = extract_icon_from_archive(archive, logo);
        }
    }

    // issue #165：Forge/NeoForge 的依赖声明位于**顶层** `[[dependencies.<自身modid>]]`
    // 表数组（不在 mods[0] 里）。modId 取自 mods[0].modId（缺失时回退依赖表键本身）。
    let self_id = toml_get("modId", "");
    if !self_id.is_empty() {
        info.mod_id = self_id.clone();
    }
    append_forge_provides(mods, &mut info.provides_ids, false);
    let dep_key = if self_id.is_empty() {
        // 无 modId 时无法定位依赖表归属 → 不猜，直接放弃（宁可漏报也不误报）
        None
    } else {
        Some(self_id)
    };
    if let Some(key) = dep_key {
        info.dependencies = extract_forge_dependencies(table.get("dependencies"), &key);
    }
    true
}

fn append_forge_provides(mods: &[toml::Value], ids: &mut Vec<String>, split_ids: bool) {
    for (index, entry) in mods.iter().enumerate() {
        let Some(id) = entry.get("modId").and_then(toml::Value::as_str) else {
            continue;
        };
        if id.trim().is_empty() {
            continue;
        }
        if index != 0 {
            if split_ids {
                append_compound_id(ids, id);
            } else {
                ids.push(id.to_owned());
            }
        }
        if let Some(toml::Value::Array(items)) = entry.get("provides") {
            ids.extend(
                items
                    .iter()
                    .filter_map(toml::Value::as_str)
                    .map(str::to_owned),
            );
        }
    }
}

/// `META-INF/mods.toml` 的 `[[mods]]` 首元素是否提供了**可用**元数据。
///
/// `modId` 是 Forge 规范里的必填字段，也是模组在这套元数据里的身份：没有它，
/// `mod_id` 恒定（`parse_forge_toml` 不敢猜依赖归属，[`extract_forge_dependencies`]
/// 因此一条都取不到），模组在扫描结果里既无身份也无依赖。
/// `displayName` / `version` / `description` 只补展示字段，救不回身份 → 不能单独算可用。
///
/// 因此只有展示字段的条目视为未填充，让调用方继续尝试另一侧（评审 sourcery 指出：
/// 原判定只要有一个字段就算成功，会吞掉同 jar 里有效的备用元数据）。
fn forge_toml_is_usable(mod_table: &toml::map::Map<String, toml::Value>) -> bool {
    mod_table
        .get("modId")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.trim().is_empty())
}

/// 提取 Forge/NeoForge 强制依赖（issue #165）：
/// TOML 里 `[[dependencies.<自身modid>]]` 展开为 `dependencies` 表 → `<自身modid>` 键
/// → **表数组**（无额外中间层），每项含 `modId` / `mandatory` / `versionRange` /
/// `type`（NeoForge 用 `type = "required" | "optional" | ...`）。
/// 收录口径（只收启动阻塞项，避免误报）：
/// - Forge：`mandatory` 非 false 才算（缺省为 true，与 Forge 语义一致）；
/// - NeoForge：若存在 `type` 字符串，则仅 `"required"` 收录；`"optional"` /
///   `"required_but_not_integrated"` 等一律排除；
/// - `modId` 缺失/空 → 跳过该项；`versionRange` 缺失或 `*` → 空串。
///
/// 内置依赖（`minecraft` / `forge` / `neoforge` / `fabricloader` 等平台自身条目）由
/// **前端**统一过滤——它们在 Forge 元数据里普遍声明为 mandatory，但恒被加载器满足。
fn extract_forge_dependencies(
    dependencies: Option<&toml::Value>,
    self_id: &str,
) -> Vec<ModDependencyInfo> {
    let Some(toml::Value::Table(dep_table)) = dependencies else {
        return Vec::new();
    };
    let Some(toml::Value::Array(entries)) = dep_table.get(self_id) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let toml::Value::Table(t) = entry else {
                return None;
            };
            let mod_id = match t.get("modId") {
                Some(toml::Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
                _ => return None,
            };
            // mandatory 缺省 true；显式 false → 非启动阻塞项
            if let Some(false) = t.get("mandatory").and_then(|v| v.as_bool()) {
                return None;
            }
            // NeoForge 的 type 优先级高于 mandatory
            if let Some(toml::Value::String(ty)) = t.get("type")
                && !ty.eq_ignore_ascii_case("required")
            {
                return None;
            }
            let version_range = match t.get("versionRange") {
                Some(toml::Value::String(s)) if s.trim() != "*" => s.clone(),
                _ => String::new(),
            };
            Some(ModDependencyInfo {
                mod_id,
                version_range,
            })
        })
        .collect()
}

/// 解析 mcmod.info：根为裸数组（源）：`Count > 0` 取首元素对象；`modList` 包装
/// （`{"modListVersion":2,"modList":[...]}`，GTNH 的 gtnhlib / BaublesExpanded 等）与
/// 单对象根同样支持。JSON 无效 / 结构不符 / 空数组 / 首元素非对象 → 元数据字段跳过。
///
/// issue #165 后续（1.12.2 世代补全）：除源有的展示字段外，还补读
/// `modid`、`useDependencyInformation=true` 时的 `requiredMods`（缺失即崩溃的硬依赖），
/// 并扫描 @Mod 字节码注解（`required-after:` / `required-before:`）——Forge 运行时
/// 强制检查的权威来源。`mcmod.info` 的 `dependencies` 列表刻意**不读**：Forge 官方
/// 语义是纯加载顺序、缺失不影响启动，收进来会把可选软依赖误报成缺失。
fn parse_mcmod_json<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    content: &str,
    info: &mut ModInfo,
) {
    // 同 fabric.mod.json：部分 jar（chisel-2.17.34-GTNH 等）的 credits 含裸换行，
    // 严格解析失败后仅在字符串内转义控制字符重试一次。
    let parsed = serde_json::from_str::<Value>(content)
        .or_else(|_| serde_json::from_str::<Value>(&escape_control_chars_in_strings(content)));
    let Ok(value) = parsed else {
        return;
    };
    let entries: &[Value] = match &value {
        Value::Array(arr) => arr,
        Value::Object(obj) => match obj.get("modList") {
            Some(Value::Array(arr)) => arr,
            Some(_) => return,
            None => std::slice::from_ref(&value),
        },
        _ => return,
    };
    if entries.is_empty() {
        return;
    }
    let Some(Value::Object(first)) = entries.first() else {
        return;
    };

    info.name = json_str(first, "name").unwrap_or_else(|| "Unknown".to_string());
    info.description = json_str(first, "description").unwrap_or_default();
    info.version = json_str(first, "version").unwrap_or_default();
    if let Some(id) = json_str(first, "modid").filter(|s| !s.trim().is_empty()) {
        info.mod_id = id.trim().to_string();
    }

    // 多条目 mcmod.info（GTNH 的 unimixins 打包了 gtnhmixins 等）：其余条目同样是本 jar
    // 提供的 id，只记主条目会把它们的依赖误报为缺失。
    for entry in entries.iter().skip(1) {
        if let Some(id) = entry
            .get("modid")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            info.provides_ids.push(id.to_string());
        }
    }

    // 源：authors 为 JsonArray → 各元素 `a!.ToString()`（元素为 null → NRE 被吞，
    // authors 保持未设置 → 仅当无 null 元素时赋值）；
    // 否则 authors 为 JsonValue（字符串/数字/布尔标量）→ 按 ',' 分割 Trim；
    // 缺失 / null / 对象 → 跳过
    if let Some(Value::Array(authors)) = first.get("authors") {
        if authors.iter().all(|a| !a.is_null()) {
            info.authors = authors.iter().map(|a| a.to_string()).collect();
        }
    } else if let Some(v @ (Value::String(_) | Value::Number(_) | Value::Bool(_))) =
        first.get("authors")
    {
        info.authors = v
            .to_string()
            .split(',')
            .map(|a| a.trim().to_string())
            .collect();
    }

    // 硬依赖 = 注解（权威）∪ requiredMods（useDependencyInformation=true 才生效；
    // FML 完整条件另需 @Mod(useMetadata=true)，见 extract_legacy_required_mods 的
    // 近似说明）。以注解为主：注解恒在，mcmod.info 依赖字段只在 useMetadata 时被采用。
    let mut deps = scan_legacy_forge_annotation_deps(archive);
    if first
        .get("useDependencyInformation")
        .and_then(|v| v.as_bool())
        == Some(true)
    {
        for dep in extract_legacy_required_mods(first.get("requiredMods")) {
            if !deps
                .iter()
                .any(|d| d.mod_id.eq_ignore_ascii_case(&dep.mod_id))
            {
                deps.push(dep);
            }
        }
    }
    info.dependencies = deps;
}

/// 扫描 jar 内 class 文件常量池中的 Forge @Mod 注解依赖声明
/// （`required-after:<modid>[@<range>]` / `required-before:<modid>[@<range>]`）。
/// 1.12.2 世代注解未经 LoaderMigration 处理时以该字符串形式留在常量池里，
/// 是 FML 实际执行强制检查的权威数据源；只匹配带 `required-` 前缀的项，
/// `after:` / `before:` 仅是加载顺序、缺失不崩溃，不收录（避免误报）。
/// 任意单步失败静默跳过（与既有解析的 catch{} 吞错约定一致）。
fn scan_legacy_forge_annotation_deps<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
) -> Vec<ModDependencyInfo> {
    const MARKERS: [&str; 2] = ["required-after:", "required-before:"];

    let mut deps: Vec<ModDependencyInfo> = Vec::new();
    // 先收集条目索引（不能在遍历时再借 archive 读其它条目，同 collect_nested_ids）
    // zip 9：`file_names()` 每项是 `ZipResult<Cow<str>>`，解码失败的条目名跳过
    let class_indices: Vec<usize> = archive
        .file_names()
        .flatten()
        .filter(|n| n.to_ascii_lowercase().ends_with(".class"))
        .map(|n| find_entry_index(archive, &n))
        .collect::<Option<Vec<_>>>()
        .unwrap_or_default();
    for index in class_indices {
        let Ok(mut entry) = archive.by_index(index) else {
            continue;
        };
        let declared = entry.size();
        let Ok(bytes) = read_zip_entry_bytes(&mut entry, declared, MAX_ZIP_BINARY_ENTRY_BYTES)
        else {
            continue;
        };
        drop(entry);
        // class 常量池字符串是修改版 UTF-8；依赖声明（modid/range）为 ASCII，
        // lossy 解码足够，也天然容错非 UTF-8 字节
        let text = String::from_utf8_lossy(&bytes);
        for marker in MARKERS {
            let mut from = 0;
            while let Some(pos) = text[from..].find(marker) {
                let start = from + pos + marker.len();
                let tail = &text[start..];
                // 注解串常见 `required-after:ic2\u{1}forestry\u{1}`：任意控制字符都视为
                // 声明结束，`;` 是老格式分隔符
                let end = tail
                    .find(|c: char| c == ';' || c < '\u{20}')
                    .unwrap_or(tail.len());
                if let Some(dep) = parse_legacy_dep_spec(tail[..end].trim()) {
                    if !deps
                        .iter()
                        .any(|d| d.mod_id.eq_ignore_ascii_case(&dep.mod_id))
                    {
                        deps.push(dep);
                    }
                }
                from = start + end;
                if from >= text.len() {
                    break;
                }
            }
        }
    }
    deps
}

/// 解析 `modid` / `modid@<version-range>`（Forge 注解依赖声明格式；
/// 空声明 / 空白 modid → None）。`*` 视为「无版本约束」→ 空串。
fn parse_legacy_dep_spec(spec: &str) -> Option<ModDependencyInfo> {
    let spec = spec.trim_matches(|c: char| c < '\u{20}').trim();
    if spec.is_empty() {
        return None;
    }
    let (mod_id, version_range) = match spec.split_once('@') {
        Some((id, range)) => (id, range),
        None => (spec, ""),
    };
    let mod_id = mod_id.trim();
    if mod_id.is_empty() {
        return None;
    }
    let version_range = match version_range.trim() {
        "*" | "" => String::new(),
        r => r.to_string(),
    };
    Some(ModDependencyInfo {
        mod_id: mod_id.to_string(),
        version_range,
    })
}

/// 提取 mcmod.info `requiredMods`（1.12.2 硬依赖：缺失即崩溃）。
/// FML 完整采用条件：`useDependencyInformation=true` **且**该 mod 声明
/// `@Mod(useMetadata=true)`（Forge 官方文档 structuring：requiredMods 缺失会崩溃，
/// dependencies 只影响加载顺序；两开关缺省均为 false）。useMetadata 是注解属性、
/// 缺省时不在常量池留字符串，无法可靠判定 → 以 `useDependencyInformation=true`
/// 近似（CodeRabbit PR #219 评审指出，父仓 ADR-101 v1.4 同步记录）：极端「声明了
/// requiredMods 却未开 useMetadata」的 jar 可能误报，为守住硬依赖告警覆盖接受
/// （漏报 = 崩溃无提示，即 issue #165 原始痛点）；`modid@[range]` / `modid`
/// 混合格式逐项解析，无效项跳过。
fn extract_legacy_required_mods(required_mods: Option<&Value>) -> Vec<ModDependencyInfo> {
    let Some(Value::Array(arr)) = required_mods else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|v| v.as_str())
        .filter_map(parse_legacy_dep_spec)
        .collect()
}

#[async_trait]
impl ModsManager for Mods {
    async fn get_mod_list(
        &self,
        mut on_progress: Option<&mut (dyn FnMut(i32, i32) + Send)>,
    ) -> Result<Vec<ModInfo>, Error> {
        let mut mod_infos = self.scan_local(&mut on_progress).await?;
        // 源 GetModList 尾部：CF/MR 哈希反查 + 图标兜底（B13 ⚠️ UNMAPPED，见方法文档）
        self.enrich_from_remote(&mut mod_infos).await;
        Ok(mod_infos)
    }

    /// 轻量扫描：仅本地扫描 + SHA1，跳过网络反查（联机 mods 匹配用）。
    async fn get_mod_list_light(&self) -> Result<Vec<ModInfo>, Error> {
        self.scan_local(&mut None).await
    }

    /// 网络反查补全远程 id（Modrinth SHA1 → project/version id、CurseForge 指纹 → mod/file id）。
    async fn enrich_mod_ids(&self, mod_infos: &mut [ModInfo]) {
        self.enrich_from_remote(mod_infos).await;
    }

    /// 禁用 Mod（源：DisableMod）：文件存在时重命名为 `{path}.disabled`
    /// 差异说明：源 File.Move 失败抛 IOException；本实现记录 stderr 后静默
    /// （trait 返回 ()，同 checksum.rs 的 IO 失败约定）
    fn disable_mod(&self, mod_file_path: &str) {
        if Path::new(mod_file_path).is_file() {
            if let Err(e) = std::fs::rename(mod_file_path, format!("{mod_file_path}.disabled")) {
                eprintln!("禁用 Mod 失败: {mod_file_path}: {e}");
            }
        }
    }

    /// 启用 Mod（源：EnableMod）：文件存在且后缀为 `.disabled`（OrdinalIgnoreCase）时，
    /// 重命名为去掉该后缀的路径（后缀 9 字节为 ASCII，字节边界安全）
    fn enable_mod(&self, mod_file_path: &str) {
        const SUFFIX: &str = ".disabled";
        if !Path::new(mod_file_path).is_file() {
            return;
        }
        if !mod_file_path
            .get(mod_file_path.len().saturating_sub(SUFFIX.len())..)
            .is_some_and(|s| s.eq_ignore_ascii_case(SUFFIX))
        {
            return;
        }
        let target = &mod_file_path[..mod_file_path.len() - SUFFIX.len()];
        if let Err(e) = std::fs::rename(mod_file_path, target) {
            eprintln!("启用 Mod 失败: {mod_file_path}: {e}");
        }
    }
}

/// issue #165 依赖解析单元测试。这些函数是模块私有（`fn parse_*`），
/// 只能内联测——外部 `tests/` 集成测试无法触及。
#[cfg(test)]
mod dependency_tests {
    use super::*;

    fn empty_info() -> ModInfo {
        ModInfo {
            name: String::new(),
            description: String::new(),
            version: String::new(),
            authors: Vec::new(),
            file_path: String::new(),
            icon: String::new(),
            curse_forge_id: 0,
            modrinth_id: String::new(),
            sha1_hash: String::new(),
            cf_hash: 0,
            modrinth_version_id: String::new(),
            curse_forge_file_id: 0,
            mod_id: String::new(),
            dependencies: Vec::new(),
            provides_ids: Vec::new(),
        }
    }

    // ── zip 条目解压上限 ──────────────────────────────────────

    #[test]
    fn oversized_zip_entry_is_rejected_not_buffered() {
        // 解压炸弹防护：条目声明/实际解压量超过 MAX_ZIP_ENTRY_BYTES 时按读取失败处理，
        // 不把它整个读进内存。此处用全零内容压缩，压缩后体积远小于解压后体积。
        let big = "0".repeat((MAX_ZIP_ENTRY_BYTES + 1024) as usize);
        let jar = test_jar_with_entries(&[("fabric.mod.json", &big)]);
        let mut archive = ZipArchive::new(Cursor::new(jar)).unwrap();
        assert!(
            read_zip_entry(&mut archive, "fabric.mod.json").is_err(),
            "超过上限的条目应判为读取失败，不得整体读入内存"
        );
    }

    #[test]
    fn binary_entry_limit_is_higher_than_text_limit() {
        // 评审 sourcery 指出：单一 8 MiB 上限会把**合法**的大号嵌套 jar / .class 判为损坏，
        // 从而漏掉它声明的 id 与注解依赖。现按内容性质分两级：文本元数据 8 MiB、
        // 二进制条目 64 MiB。本用例固定这个关系，防止有人把两级并回一级。
        assert!(
            MAX_ZIP_BINARY_ENTRY_BYTES > MAX_ZIP_ENTRY_BYTES,
            "二进制条目上限必须高于文本条目上限，否则大号嵌套 jar 会被误判为损坏"
        );
        // 介于两者之间的条目：文本读取应失败，二进制读取应成功
        let between = MAX_ZIP_ENTRY_BYTES + 1024;
        assert!(between < MAX_ZIP_BINARY_ENTRY_BYTES);
        let payload = vec![0u8; between as usize];
        assert!(
            read_zip_entry_bytes(&mut Cursor::new(&payload), between, MAX_ZIP_ENTRY_BYTES).is_err(),
            "文本上限应拒绝 {between} 字节的条目"
        );
        assert!(
            read_zip_entry_bytes(
                &mut Cursor::new(&payload),
                between,
                MAX_ZIP_BINARY_ENTRY_BYTES
            )
            .is_ok(),
            "二进制上限应接受 {between} 字节的条目（合法的大号嵌套 jar 不该被丢）"
        );
    }

    #[test]
    fn oversized_zip_entry_stops_reading_at_limit() {
        // 评审 sourcery 指出：上一项只断言「返回 Err」——若实现先读完整个条目再判超限，
        // 断言照样通过，但内存已经爆了。这里用计数 reader 断言**实际读取量被卡在上限**。
        struct Counting<R> {
            inner: R,
            read: u64,
        }
        impl<R: Read> Read for Counting<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.read += n as u64;
                Ok(n)
            }
        }

        // 声明的长度已经超限 → 一个字节都不该读
        let payload = vec![0u8; 1024];
        let mut declared_too_big = Counting {
            inner: Cursor::new(payload.clone()),
            read: 0,
        };
        assert!(
            read_zip_entry_bytes(
                &mut declared_too_big,
                MAX_ZIP_ENTRY_BYTES + 1,
                MAX_ZIP_ENTRY_BYTES
            )
            .is_err(),
            "声明长度超限应直接失败"
        );
        assert_eq!(
            declared_too_big.read, 0,
            "声明长度超限时不应读取任何字节，实际读了 {} 字节",
            declared_too_big.read
        );

        // 声明长度撒谎（报小、实际很大）→ 读取量也必须停在上限附近，而不是读完
        let huge = vec![0u8; (MAX_ZIP_ENTRY_BYTES as usize) * 3];
        let mut lying = Counting {
            inner: Cursor::new(huge),
            read: 0,
        };
        assert!(
            read_zip_entry_bytes(&mut lying, 1, MAX_ZIP_ENTRY_BYTES).is_err(),
            "实读超限也必须失败"
        );
        assert!(
            lying.read <= MAX_ZIP_ENTRY_BYTES + 1,
            "实读超限时应停止读取，实际读了 {} 字节（上限 {}）",
            lying.read,
            MAX_ZIP_ENTRY_BYTES
        );
    }

    #[test]
    fn unreadable_entry_falls_back_to_next_format() {
        // 评审 sourcery 指出：修复前某个条目读取失败（压缩数据损坏等）会让
        // try_parse_mod_metadata 整体返回，连带丢掉同 jar 里完好的另一侧元数据。
        // 现只把该格式判为不可用并继续。此处把首选侧（Forge 侧先读 mods.toml）
        // 的内容写成非法 UTF-8 之外的损坏形态不易构造，故用「条目存在但解压后超限」
        // 复现读取失败路径（同属 Err(_) 分支）。
        let (game_dir, mods_dir) = temp_game_dir("unreadable-entry");
        let big = "0".repeat((MAX_ZIP_ENTRY_BYTES + 1024) as usize);
        write_jar(
            &mods_dir.join("broken-1.0.jar"),
            &[
                ("META-INF/mods.toml", &big),
                (
                    "fabric.mod.json",
                    r#"{"id":"broken","name":"Fabric Side","version":"1.0"}"#,
                ),
            ],
        );

        // Forge 实例先读 mods.toml（读到 Err）→ 必须继续回退到 fabric 侧
        let list = scan(&game_dir, Some("forge"));
        let m = find(&list, "broken-1.0.jar");
        assert_eq!(
            m.mod_id, "broken",
            "首选侧条目读取失败不应中止整个解析，应回退下一格式"
        );
        assert_eq!(m.name, "Fabric Side");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn oversized_entry_does_not_drop_other_side_metadata() {
        // 超限条目只影响它自己：同 jar 的另一侧元数据仍应被正常解析
        let (game_dir, mods_dir) = temp_game_dir("oversized-entry");
        let big = "0".repeat((MAX_ZIP_ENTRY_BYTES + 1024) as usize);
        write_jar(
            &mods_dir.join("bomb-1.0.jar"),
            &[
                ("fabric.mod.json", &big),
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
[[mods]]
modId="bomb"
displayName="Forge Side"
version="1.0"
"#,
                ),
            ],
        );

        let list = scan(&game_dir, None);
        let m = find(&list, "bomb-1.0.jar");
        assert_eq!(m.mod_id, "bomb", "超限的 fabric 侧不应连带丢掉 mods.toml");
        assert_eq!(m.name, "Forge Side");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    // ── fabric ────────────────────────────────────────────────

    #[test]
    fn fabric_parses_mod_id_and_depends() {
        let json = r#"{
            "id": "create",
            "name": "Create",
            "version": "0.5.1f",
            "depends": {
                "minecraft": ">=1.20.1",
                "fabricloader": ">=0.14.21",
                "flywheel": ">=0.6.10"
            }
        }"#;
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), json, &mut info);

        assert_eq!(info.mod_id, "create");
        let deps: Vec<(&str, &str)> = info
            .dependencies
            .iter()
            .map(|d| (d.mod_id.as_str(), d.version_range.as_str()))
            .collect();
        assert!(deps.contains(&("minecraft", ">=1.20.1")));
        assert!(deps.contains(&("fabricloader", ">=0.14.21")));
        assert!(deps.contains(&("flywheel", ">=0.6.10")));
        assert_eq!(deps.len(), 3);
    }

    #[test]
    fn fabric_wildcard_version_becomes_empty_range() {
        let json = r#"{"id":"a","depends":{"other":"*"}}"#;
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.dependencies.len(), 1);
        assert_eq!(info.dependencies[0].mod_id, "other");
        assert_eq!(info.dependencies[0].version_range, "");
    }

    #[test]
    fn fabric_array_version_joins_with_or() {
        let json = r#"{"id":"a","depends":{"other":[">=1.0","<2.0"]}}"#;
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.dependencies[0].version_range, ">=1.0 || <2.0");
    }

    #[test]
    fn fabric_ignores_non_blocking_relations() {
        // recommends / suggests / breaks / conflicts 不是启动阻塞项 → 不收录
        let json = r#"{
            "id": "a",
            "depends": {"required_mod": "*"},
            "recommends": {"nice_to_have": "*"},
            "suggests": {"maybe": "*"},
            "breaks": {"incompatible": "*"},
            "conflicts": {"also_bad": "*"}
        }"#;
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.dependencies.len(), 1);
        assert_eq!(info.dependencies[0].mod_id, "required_mod");
    }

    #[test]
    fn fabric_missing_depends_is_empty() {
        let json = r#"{"id":"a","name":"A"}"#;
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), json, &mut info);
        assert!(info.dependencies.is_empty());
        assert_eq!(info.mod_id, "a");
    }

    #[test]
    fn fabric_invalid_json_leaves_fields_untouched() {
        let mut info = empty_info();
        let _ = parse_fabric_json(&mut dummy_archive(), "not json", &mut info);
        assert!(info.mod_id.is_empty());
        assert!(info.dependencies.is_empty());
    }

    #[test]
    fn fabric_tolerates_bare_newline_in_strings() {
        // BetterEnd 4.0.11：description 里有裸 LF，严格解析失败 → 依赖被误报缺失
        let json = "{\n  \"id\": \"betterend\",\n  \"name\": \"Better End\",\n  \"description\": \"first line\nsecond line\",\n  \"depends\": {\"fabricloader\": \">=0.14\"}\n}";
        let mut info = empty_info();
        assert!(parse_fabric_json(&mut dummy_archive(), json, &mut info));
        assert_eq!(info.mod_id, "betterend");
        assert!(info.description.contains("first line\nsecond line"));
        assert_eq!(info.dependencies.len(), 1);
        assert_eq!(info.dependencies[0].mod_id, "fabricloader");
    }

    #[test]
    fn fabric_escaping_retry_preserves_escaped_quotes() {
        let json = "{\"id\":\"a\",\"description\":\"say \\\"hi\\\"\nnext\"}";
        let mut info = empty_info();
        assert!(parse_fabric_json(&mut dummy_archive(), json, &mut info));
        assert_eq!(info.mod_id, "a");
        assert!(info.description.contains("say \"hi\""));
        assert!(info.description.contains("next"));
    }

    // ── forge / neoforge ──────────────────────────────────────

    #[test]
    fn forge_parses_mandatory_dependencies() {
        let toml = r#"
modLoader="javafml"
[[mods]]
modId="mekanism"
displayName="Mekanism"
version="10.4.5"
[[dependencies.mekanism]]
    modId="minecraft"
    mandatory=true
    versionRange="[1.20.1,1.21)"
[[dependencies.mekanism]]
    modId="forge"
    mandatory=true
    versionRange="[47,)"
[[dependencies.mekanism]]
    modId="optionalmod"
    mandatory=false
    versionRange="[1.0,)"
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);

        assert_eq!(info.mod_id, "mekanism");
        let deps: Vec<(&str, &str)> = info
            .dependencies
            .iter()
            .map(|d| (d.mod_id.as_str(), d.version_range.as_str()))
            .collect();
        assert_eq!(deps.len(), 2, "mandatory=false 不应收录: {deps:?}");
        assert!(deps.contains(&("minecraft", "[1.20.1,1.21)")));
        assert!(deps.contains(&("forge", "[47,)")));
    }

    #[test]
    fn forge_mandatory_defaults_true_when_absent() {
        let toml = r#"
[[mods]]
modId="m"
[[dependencies.m]]
    modId="needed"
    versionRange="[1,)"
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);
        assert_eq!(info.dependencies.len(), 1);
        assert_eq!(info.dependencies[0].mod_id, "needed");
    }

    #[test]
    fn neoforge_type_optional_excluded() {
        let toml = r#"
[[mods]]
modId="m"
[[dependencies.m]]
    modId="req"
    type="required"
    versionRange="[1,)"
[[dependencies.m]]
    modId="opt"
    type="optional"
    versionRange="[1,)"
[[dependencies.m]]
    modId="notintegrated"
    type="required_but_not_integrated"
    versionRange="[1,)"
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);
        let ids: Vec<&str> = info
            .dependencies
            .iter()
            .map(|d| d.mod_id.as_str())
            .collect();
        assert_eq!(ids, vec!["req"], "只有 type=required 收录，实际: {ids:?}");
    }

    #[test]
    fn forge_deps_ignored_when_mod_id_absent() {
        // 无 mods[0].modId 时无法定位依赖表归属 → 不猜（宁可漏报不误报）
        let toml = r#"
[[mods]]
displayName="Mystery"
[[dependencies.something]]
    modId="x"
    mandatory=true
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);
        assert!(info.mod_id.is_empty());
        assert!(info.dependencies.is_empty());
    }

    #[test]
    fn forge_deps_not_read_from_other_mod_id_table() {
        // 依赖表键与自身 modId 不符 → 不取（避免把别人的依赖表算到自己头上）
        let toml = r#"
[[mods]]
modId="m"
[[dependencies.other]]
    modId="x"
    mandatory=true
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);
        assert_eq!(info.mod_id, "m");
        assert!(info.dependencies.is_empty());
    }

    #[test]
    fn forge_wildcard_range_becomes_empty() {
        let toml = r#"
[[mods]]
modId="m"
[[dependencies.m]]
    modId="x"
    mandatory=true
    versionRange="*"
"#;
        let mut info = empty_info();
        let _ = parse_forge_toml(&mut dummy_archive(), toml, &mut info);
        assert_eq!(info.dependencies[0].version_range, "");
    }

    #[test]
    fn forge_multiple_mods_entries_collect_provides_ids() {
        let toml = r#"
[[mods]]
modId="bundle.main"
displayName="Main"
[[mods]]
modId="bundle.extra"
displayName="Extra"
[[mods]]
modId=""
"#;
        let mut info = empty_info();
        assert!(parse_forge_toml(&mut dummy_archive(), toml, &mut info));
        assert_eq!(info.mod_id, "bundle.main");
        assert_eq!(info.provides_ids, vec!["bundle.extra".to_string()]);
    }

    // ── 缓存 round-trip（新字段必须能持久化并读回） ──────────────

    #[test]
    fn cached_meta_roundtrips_dependency_fields() {
        let meta = CachedModMeta {
            v: MOD_META_CACHE_VERSION,
            size: 10,
            mtime: 20,
            file_key: 30,
            sha1: "abc".to_string(),
            cf_hash: 1,
            name: "N".to_string(),
            description: "D".to_string(),
            version: "V".to_string(),
            authors: vec!["A".to_string()],
            icon_sha1: None,
            mod_id: "self".to_string(),
            dependencies: vec![ModDependencyInfo {
                mod_id: "dep".to_string(),
                version_range: ">=1".to_string(),
            }],
            provides_ids: vec!["nested-sub".to_string()],
        };
        let json = serde_json::to_vec(&meta).unwrap();
        let back: CachedModMeta = serde_json::from_slice(&json).unwrap();
        assert_eq!(back.mod_id, "self");
        assert_eq!(back.dependencies.len(), 1);
        assert_eq!(back.dependencies[0].mod_id, "dep");
        assert_eq!(back.provides_ids, vec!["nested-sub".to_string()]);
    }

    #[test]
    fn cached_meta_accepts_legacy_json_without_new_fields() {
        // 升级前写的缓存文件没有新字段 → 必须仍能反序列化（serde default），
        // 否则每个 jar 的缓存都会失效并回落到全量重扫。
        let legacy = r#"{"size":1,"mtime":2,"sha1":"s","cfHash":3,"name":"n",
            "description":"d","version":"v","authors":[],"iconSha1":null}"#;
        let meta: CachedModMeta = serde_json::from_str(legacy).unwrap();
        assert!(meta.mod_id.is_empty());
        assert!(meta.dependencies.is_empty());
        assert!(meta.provides_ids.is_empty());
        // 缺文件身份 = 引入该字段之前的条目 → 与任何真实身份都不等（等价未命中）
        assert_eq!(meta.file_key, 0);
    }

    #[test]
    fn legacy_cache_version_forces_rescan() {
        // 核心回归：旧缓存（无 v 字段 / v 不匹配）即使 size+mtime 完全一致，
        // 也必须判为未命中。否则升级后 jar 未变 → 复用旧缓存 → 新的依赖字段
        // 被 serde default 读成空 → issue #165 功能静默失效（真实踩过）。
        let dir = std::env::temp_dir().join(format!("qomicex-cachever-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("m.json");

        // v=0（缺省，等价于老缓存）
        let old = r#"{"size":100,"mtime":200,"sha1":"s","cfHash":0,"name":"n",
            "description":"d","version":"v","authors":[],"iconSha1":null,
            "modId":"m","dependencies":[]}"#;
        std::fs::write(&f, old).unwrap();
        assert!(
            load_cached_mod(&f, 100, 200, 300).is_none(),
            "旧版本缓存必须判为未命中（否则新字段读不到）"
        );

        // v 匹配 → 命中
        let ok = format!(
            r#"{{"v":{MOD_META_CACHE_VERSION},"size":100,"mtime":200,"fileKey":300,
                "sha1":"s","cfHash":0,
                "name":"n","description":"d","version":"v","authors":[],"iconSha1":null,
                "modId":"m","dependencies":[],"providesIds":["sub"]}}"#
        );
        std::fs::write(&f, ok).unwrap();
        let hit = load_cached_mod(&f, 100, 200, 300).expect("版本一致应命中");
        assert_eq!(hit.provides_ids, vec!["sub".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_scan_does_not_write_cache_entry() {
        // 评审 sourcery 指出：并发扫描同一 jar 时，先开始、后完成的旧扫描会覆盖较新的条目。
        // 现写入前按 jar 当前身份复核：解析期间 jar 已被替换 → 不写，交给下次扫描重扫。
        let dir = std::env::temp_dir().join(format!("qomicex-stale-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let jar = dir.join("m.jar");
        std::fs::write(&jar, b"payload").unwrap();
        let (_, _, fresh_key) = jar_identity(jar.to_str().unwrap()).expect("stat 成功");
        let cache_file = dir.join("entry.json");

        let meta = |file_key: u64| CachedModMeta {
            v: MOD_META_CACHE_VERSION,
            size: 7,
            mtime: 1,
            file_key,
            sha1: "s".to_string(),
            cf_hash: 0,
            name: "n".to_string(),
            description: String::new(),
            version: String::new(),
            authors: Vec::new(),
            icon_sha1: None,
            mod_id: "m".to_string(),
            dependencies: Vec::new(),
            provides_ids: Vec::new(),
        };

        // 身份对不上（模拟「解析完才发现 jar 被换」）→ 不落盘
        save_cached_mod(
            &cache_file,
            &meta(fresh_key.wrapping_add(1)),
            jar.to_str().unwrap(),
        );
        assert!(
            !cache_file.exists(),
            "过期扫描不得写入缓存条目（否则旧结论会冒充当前 jar）"
        );

        // 身份一致 → 正常落盘
        save_cached_mod(&cache_file, &meta(fresh_key), jar.to_str().unwrap());
        assert!(cache_file.exists(), "身份一致应写入缓存条目");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cache_entry_requires_matching_file_identity() {
        // 评审 sourcery 指出：同名替换的 jar 只要 size 与毫秒 mtime 不变，旧的 size+mtime
        // 校验就会采信旧条目，把旧 jar 的依赖当成新 jar 的结论。
        // 现缓存额外记录文件身份（[`jar_file_key`]），身份变了即判未命中。
        let dir = std::env::temp_dir().join(format!("qomicex-filekey-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("m.json");

        let entry = format!(
            r#"{{"v":{MOD_META_CACHE_VERSION},"size":100,"mtime":200,"fileKey":300,
                "sha1":"old","cfHash":0,
                "name":"old","description":"d","version":"v","authors":[],"iconSha1":null,
                "modId":"old","dependencies":[],"providesIds":[]}}"#
        );
        std::fs::write(&f, entry).unwrap();

        assert!(
            load_cached_mod(&f, 100, 200, 301).is_none(),
            "size 与 mtime 相同但文件身份变了 → 必须重扫（同名替换）"
        );
        assert!(
            load_cached_mod(&f, 101, 200, 300).is_none(),
            "size 变化仍必须重扫"
        );
        assert!(
            load_cached_mod(&f, 100, 200, 300).is_some(),
            "三者全同才命中"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 这些解析函数只在「图标路径为空」时才需要读 zip；测试数据均不带 icon 字段，
    /// 因此传一个空归档即可（任何读取都会因找不到条目而返回空串）。
    fn dummy_archive() -> ZipArchive<Cursor<Vec<u8>>> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            w.start_file("placeholder.txt", opts).unwrap();
            w.write_all(b"x").unwrap();
            w.finish().unwrap();
        }
        ZipArchive::new(Cursor::new(buf)).unwrap()
    }

    // ── 端到端：真实 jar → 完整扫描管线（scan_local）────────────────
    // 上面的测试直接调 `parse_*`，只证明解析函数本身对。这里构造**真实 zip**，
    // 走 `Mods::new(...).get_mod_list_light()`，证明数据确实能从磁盘上的 jar
    // 一路流到 `Vec<ModInfo>`（即 backend metadata 端点的数据来源）。

    /// 把 (条目名, 内容) 写成真实 zip 文件。
    fn write_jar(path: &std::path::Path, entries: &[(&str, &str)]) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
        for (name, content) in entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    /// 创建临时 gameDir（含 mods/ 子目录），返回 (gameDir, modsDir)。
    fn temp_game_dir(tag: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-dep-e2e-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mods_dir = dir.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();
        (dir, mods_dir)
    }

    /// 用给定 gameDir 跑一次真实扫描（version_segmented=false → 读 {gameDir}/mods）。
    /// `loader` 为 None → 与修复前一致的 Fabric 优先顺序。
    fn scan(game_dir: &std::path::Path, loader: Option<&str>) -> Vec<ModInfo> {
        scan_inner(game_dir, loader, None).0
    }

    /// 同上，但启用 per-jar 磁盘缓存（`icon_cache_dir`），并返回本次命中的缓存条数。
    fn scan_with_cache(
        game_dir: &std::path::Path,
        loader: Option<&str>,
        cache_dir: &std::path::Path,
    ) -> (Vec<ModInfo>, u64) {
        scan_inner(game_dir, loader, Some(cache_dir.to_path_buf()))
    }

    fn scan_inner(
        game_dir: &std::path::Path,
        loader: Option<&str>,
        cache_dir: Option<PathBuf>,
    ) -> (Vec<ModInfo>, u64) {
        let mods = Mods::new(
            reqwest::Client::new(),
            game_dir.to_string_lossy().into_owned(),
            "1.20.1".to_string(),
            false,
            String::new(),
            cache_dir,
            loader.map(str::to_string),
        );
        let list = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(mods.get_mod_list_light())
            .unwrap();
        (list, mods.cache_hit_count())
    }

    fn find<'a>(list: &'a [ModInfo], file_name: &str) -> &'a ModInfo {
        list.iter()
            .find(|m| {
                Path::new(&m.file_path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    == Some(file_name.to_string())
            })
            .unwrap_or_else(|| {
                panic!(
                    "未找到 {file_name}: {:?}",
                    list.iter().map(|m| &m.file_path).collect::<Vec<_>>()
                )
            })
    }

    #[test]
    fn e2e_fabric_jar_exposes_mod_id_and_dependencies() {
        let (game_dir, mods_dir) = temp_game_dir("fabric");
        write_jar(
            &mods_dir.join("create-0.5.1f.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"create","name":"Create","version":"0.5.1f",
                    "depends":{"minecraft":">=1.20.1","flywheel":">=0.6.10","missinglib":"*"}}"#,
            )],
        );
        write_jar(
            &mods_dir.join("flywheel-0.6.10.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"flywheel","name":"Flywheel","version":"0.6.10"}"#,
            )],
        );

        let list = scan(&game_dir, None);
        let create = find(&list, "create-0.5.1f.jar");
        assert_eq!(create.mod_id, "create", "fabric id 必须落到 mod_id");
        let ids: Vec<&str> = create
            .dependencies
            .iter()
            .map(|d| d.mod_id.as_str())
            .collect();
        assert!(ids.contains(&"flywheel"), "deps: {ids:?}");
        assert!(ids.contains(&"missinglib"), "deps: {ids:?}");
        assert!(ids.contains(&"minecraft"), "deps: {ids:?}");
        assert_eq!(
            create
                .dependencies
                .iter()
                .find(|d| d.mod_id == "missinglib")
                .unwrap()
                .version_range,
            "",
            "'*' 应归一化为空串"
        );
        assert_eq!(
            create
                .dependencies
                .iter()
                .find(|d| d.mod_id == "flywheel")
                .unwrap()
                .version_range,
            ">=0.6.10"
        );
        // 前置自身也带 id → 前端判定才能匹配上
        assert_eq!(find(&list, "flywheel-0.6.10.jar").mod_id, "flywheel");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    // ── 嵌套 Jar-in-Jar（真实数据暴露的误报来源）─────────────────────
    // 实测：Fabulously Optimized（Fabric，38 mod）中 `fabric-api` 顶层 id 只有
    // `fabric-api`，但其 META-INF/jars/ 下嵌了 44 个 jar，提供
    // `fabric-lifecycle-events-v1` 等子模块 id；只读顶层 id 会让 7 个 mod 误报缺失。

    /// 构造一个嵌套 jar 的字节（内含 fabric.mod.json）。
    fn nested_jar_bytes(id: &str) -> Vec<u8> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            w.start_file("fabric.mod.json", opts).unwrap();
            w.write_all(format!(r#"{{"id":"{id}","name":"{id}"}}"#).as_bytes())
                .unwrap();
            w.finish().unwrap();
        }
        buf
    }

    /// 把嵌套 jar 作为一个条目写进外层容器 jar。
    fn write_container_jar(
        path: &std::path::Path,
        top_id: &str,
        nested: &[(&str, Vec<u8>)],
        extra_entries: &[(&str, &str)],
    ) {
        use std::io::Write;
        let file = std::fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
        zip.start_file("fabric.mod.json", opts).unwrap();
        zip.write_all(format!(r#"{{"id":"{top_id}","name":"{top_id}"}}"#).as_bytes())
            .unwrap();
        for (name, bytes) in nested {
            zip.start_file(name.to_string(), opts).unwrap();
            zip.write_all(bytes).unwrap();
        }
        for (name, content) in extra_entries {
            zip.start_file(*name, opts).unwrap();
            zip.write_all(content.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn e2e_nested_aliases_survive_cache_without_inheriting_dependencies() {
        let (game_dir, mods_dir) = temp_game_dir("nested-alias");
        let cache = game_dir.join("cache");
        let nested = test_jar_with_entries(&[(
            "fabric.mod.json",
            r#"{"id":"cloth-config","description":"locked
cloth config","provides":["cloth-config2"," CLOTH-CONFIG2 ","freecam","",42],
                "depends":{"nested-only":"*"}}"#,
        )]);
        write_container_jar(
            &mods_dir.join("freecam.jar"),
            "freecam",
            &[("META-INF/jars/cloth-config.jar", nested)],
            &[],
        );
        for hits in [0, 1] {
            let (mods, actual) = scan_with_cache(&game_dir, Some("fabric"), &cache);
            assert_eq!(actual, hits);
            let freecam = find(&mods, "freecam.jar");
            assert_eq!(freecam.provides_ids, ["cloth-config", "cloth-config2"]);
            assert!(freecam.dependencies.is_empty());
        }
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn nested_aliases_follow_loader_side_and_require_a_valid_id() {
        let nested = test_jar_with_entries(&[
            ("fabric.mod.json", r#"{"provides":["orphan"]}"#),
            (
                "META-INF/mods.toml",
                r#"[[mods]]
modId="forge_lib"
provides=["forge_alias"]
[[mods]]
modId="second"
provides=["second_alias"]"#,
            ),
            (
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId=\"neo_lib\"\nprovides=[\"neo_alias\"]",
            ),
        ]);
        let dual = test_jar_with_entries(&[
            (
                "fabric.mod.json",
                r#"{"id":"fabric_lib","provides":["fabric_alias"]}"#,
            ),
            (
                "META-INF/mods.toml",
                "[[mods]]\nmodId=\"forge_dual\"\nprovides=[\"forge_dual_alias\"]",
            ),
            (
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId=\"neo_dual\"\nprovides=[\"neo_dual_alias\"]",
            ),
        ]);
        let (game_dir, mods_dir) = temp_game_dir("nested-alias-side");
        write_container_jar(
            &mods_dir.join("container.jar"),
            "container",
            &[
                ("META-INF/jarjar/lib.jar", nested),
                ("META-INF/jarjar/dual.jar", dual),
            ],
            &[(
                "META-INF/jarjar/metadata.json",
                r#"{"jars":[{"path":"META-INF/jarjar/lib.jar"},{"path":"META-INF/jarjar/dual.jar"}]}"#,
            )],
        );
        let mods = scan(&game_dir, Some("fabric"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            [
                "forge_lib",
                "forge_alias",
                "second",
                "second_alias",
                "fabric_lib",
                "fabric_alias"
            ]
        );
        let mods = scan(&game_dir, Some("forge"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            [
                "forge_lib",
                "forge_alias",
                "second",
                "second_alias",
                "forge_dual",
                "forge_dual_alias"
            ]
        );
        let mods = scan(&game_dir, Some("neoforge"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            ["neo_lib", "neo_alias", "neo_dual", "neo_dual_alias"]
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn nested_compound_ids_become_component_aliases() {
        let nested = test_jar_with_entries(&[
            (
                "fabric.mod.json",
                r#"{"id":"fabric_one|fabric_two","provides":["fabric_alias"]}"#,
            ),
            (
                "META-INF/mods.toml",
                r#"[[mods]]
modId="forge_one|forge_two"
provides=["forge_alias"]
[[mods]]
modId="forge_three|forge_four""#,
            ),
            (
                "META-INF/neoforge.mods.toml",
                "[[mods]]\nmodId=\"neo_one|neo_two\"",
            ),
        ]);
        let (game_dir, mods_dir) = temp_game_dir("nested-compound");
        write_container_jar(
            &mods_dir.join("container.jar"),
            "container",
            &[("META-INF/jarjar/lib.jar", nested)],
            &[(
                "META-INF/jarjar/metadata.json",
                r#"{"jars":[{"path":"META-INF/jarjar/lib.jar"}]}"#,
            )],
        );
        let mods = scan(&game_dir, Some("fabric"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            ["fabric_one", "fabric_two", "fabric_alias"]
        );
        let mods = scan(&game_dir, Some("forge"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            [
                "forge_one",
                "forge_two",
                "forge_alias",
                "forge_three",
                "forge_four"
            ]
        );
        let mods = scan(&game_dir, Some("neoforge"));
        assert_eq!(
            find(&mods, "container.jar").provides_ids,
            ["neo_one", "neo_two"]
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn nested_aliases_are_cleaned_before_mcmod_read_failure() {
        let nested = test_jar_with_entries(&[(
            "fabric.mod.json",
            r#"{"id":"nested","provides":[" alias ","ALIAS","nested",""]}"#,
        )]);
        let mut outer = Vec::new();
        {
            use std::io::Write;
            let mut zip = zip::ZipWriter::new(Cursor::new(&mut outer));
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            zip.start_file("META-INF/jars/nested.jar", opts).unwrap();
            zip.write_all(&nested).unwrap();
            zip.start_file("mcmod.info", opts).unwrap();
            zip.write_all(&vec![b' '; (MAX_ZIP_ENTRY_BYTES + 1) as usize])
                .unwrap();
            zip.finish().unwrap();
        }
        let mut info = empty_info();
        parse_metadata(&outer, &mut info, LoaderSide::Fabric);
        assert_eq!(info.provides_ids, ["nested", "alias"]);
    }

    #[test]
    fn e2e_fabric_nested_jars_expose_submodule_ids() {
        let (game_dir, mods_dir) = temp_game_dir("jij-fabric");
        // 容器 jar：模拟 fabric-api（顶层 id 是 fabric-api，子模块 id 在内层）
        write_container_jar(
            &mods_dir.join("fabric-api-0.161.0.jar"),
            "fabric-api",
            &[
                (
                    "META-INF/jars/fabric-lifecycle-events-v1-4.1.9.jar",
                    nested_jar_bytes("fabric-lifecycle-events-v1"),
                ),
                (
                    "META-INF/jars/fabric-resource-loader-v0-3.3.26.jar",
                    nested_jar_bytes("fabric-resource-loader-v0"),
                ),
            ],
            &[],
        );
        // 依赖子模块的使用者：修复前会被误报缺失
        write_jar(
            &mods_dir.join("modmenu-21.0.0.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"modmenu","name":"Mod Menu",
                    "depends":{"fabric-lifecycle-events-v1":"*","fabric-resource-loader-v0":"*"}}"#,
            )],
        );

        let list = scan(&game_dir, None);
        let api = find(&list, "fabric-api-0.161.0.jar");
        assert_eq!(api.mod_id, "fabric-api");
        let provided: Vec<&str> = api.provides_ids.iter().map(|s| s.as_str()).collect();
        assert!(
            provided.contains(&"fabric-lifecycle-events-v1"),
            "嵌套子模块 id 必须被收集: {provided:?}"
        );
        assert!(
            provided.contains(&"fabric-resource-loader-v0"),
            "{provided:?}"
        );
        // 自身 id 不应混进 provides_ids（避免重复计入）
        assert!(!provided.contains(&"fabric-api"), "{provided:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_forge_provides_aliases_are_collected() {
        // 真实形状（FFAPI 0.92.6 的 META-INF/mods.toml）：provides 声明别名 id。
        // 不解析它，Forge 实例里 Fabric 模组的 `fabric-api` 依赖永远匹配不上（issue #373）。
        let (game_dir, mods_dir) = temp_game_dir("forge-provides");
        write_jar(
            &mods_dir.join("fabric-api-0.92.6.jar"),
            &[(
                "META-INF/mods.toml",
                r#"modLoader = "javafml"
loaderVersion = "[47,)"
license = "Apache-2.0"

[[mods]]
  modId = "fabric_api"
  version = "0.92.6"
  displayName = "Forgified Fabric API"
  provides = ["fabric", "Fabric", "fabric-api", "fabric_api", "  "]
"#,
            )],
        );

        let list = scan(&game_dir, Some("forge"));
        let api = find(&list, "fabric-api-0.92.6.jar");
        assert_eq!(api.mod_id, "fabric_api");
        assert_eq!(
            api.provides_ids,
            vec!["fabric".to_string(), "fabric-api".to_string()],
            "provides 必须并入 providesIds，去重且排除自身 id"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_fabric_provides_aliases_are_collected() {
        // fabric.mod.json 的 provides 同样是别名 id（bundle 型模组常用）。
        let (game_dir, mods_dir) = temp_game_dir("fabric-provides");
        write_jar(
            &mods_dir.join("bundle-1.0.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"bundle","name":"Bundle","provides":["wom","WOM","","bundle"]}"#,
            )],
        );

        let list = scan(&game_dir, Some("fabric"));
        let bundle = find(&list, "bundle-1.0.jar");
        assert_eq!(bundle.provides_ids, vec!["wom".to_string()]);
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_forge_jarjar_nested_jars_expose_submodule_ids() {
        let (game_dir, mods_dir) = temp_game_dir("jij-forge");
        // 模拟 Forge JarJar：metadata.json 指定嵌套 jar 路径
        write_container_jar(
            &mods_dir.join("create-1.20.1.jar"),
            "create",
            &[(
                "META-INF/jarjar/flywheel-forge-0.6.11.jar",
                nested_jar_bytes("flywheel"),
            )],
            &[(
                "META-INF/jarjar/metadata.json",
                r#"{"jars":[{"identifier":{"group":"g","artifact":"a"},
                    "version":{"range":"[0.6.11,)","artifactVersion":"0.6.11-13"},
                    "path":"META-INF/jarjar/flywheel-forge-0.6.11.jar",
                    "isObfuscated":false}]}"#,
            )],
        );

        let list = scan(&game_dir, None);
        let create = find(&list, "create-1.20.1.jar");
        assert_eq!(create.mod_id, "create");
        assert_eq!(
            create.provides_ids,
            vec!["flywheel".to_string()],
            "JarJar metadata.json 指向的嵌套 jar id 必须被收集"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_jar_without_nested_jars_has_empty_provides_ids() {
        let (game_dir, mods_dir) = temp_game_dir("no-jij");
        write_jar(
            &mods_dir.join("plain-1.0.jar"),
            &[("fabric.mod.json", r#"{"id":"plain","name":"Plain"}"#)],
        );
        let list = scan(&game_dir, None);
        assert!(list[0].provides_ids.is_empty(), "无嵌套 jar → 空列表");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_corrupt_nested_jar_is_skipped_not_fatal() {
        // 异常：嵌套 jar 数据损坏 → 跳过该项，不影响外层解析
        let (game_dir, mods_dir) = temp_game_dir("jij-corrupt");
        write_container_jar(
            &mods_dir.join("broken-1.0.jar"),
            "broken",
            &[
                ("META-INF/jars/corrupt.jar", b"not a zip at all".to_vec()),
                ("META-INF/jars/good.jar", nested_jar_bytes("good-submodule")),
            ],
            &[],
        );
        let list = scan(&game_dir, None);
        let broken = find(&list, "broken-1.0.jar");
        assert_eq!(broken.mod_id, "broken", "损坏的嵌套 jar 不应影响外层 id");
        assert_eq!(
            broken.provides_ids,
            vec!["good-submodule".to_string()],
            "损坏项被跳过，其余正常项仍要收集"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_forge_jar_exposes_mandatory_dependencies_only() {
        let (game_dir, mods_dir) = temp_game_dir("forge");
        write_jar(
            &mods_dir.join("mekanism-10.4.5.jar"),
            &[(
                "META-INF/mods.toml",
                r#"
modLoader="javafml"
[[mods]]
modId="mekanism"
displayName="Mekanism"
version="10.4.5"
[[dependencies.mekanism]]
    modId="minecraft"
    mandatory=true
    versionRange="[1.20.1,1.21)"
[[dependencies.mekanism]]
    modId="forge"
    mandatory=true
    versionRange="[47,)"
[[dependencies.mekanism]]
    modId="optional_extra"
    mandatory=false
    versionRange="[1.0,)"
"#,
            )],
        );

        let list = scan(&game_dir, None);
        let mek = find(&list, "mekanism-10.4.5.jar");
        assert_eq!(mek.mod_id, "mekanism");
        let ids: Vec<&str> = mek.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            ids.contains(&"minecraft") && ids.contains(&"forge"),
            "mandatory 依赖应解析: {ids:?}"
        );
        assert!(
            !ids.contains(&"optional_extra"),
            "mandatory=false 不应收录: {ids:?}"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_disabled_jar_is_still_scanned_with_dependency_data() {
        // 边界：`.disabled` 文件同样要解析出 id/依赖——前端「严格口径」靠
        // active=false 把被禁用的前置排除出「已提供」集合，数据必须齐全。
        let (game_dir, mods_dir) = temp_game_dir("disabled");
        write_jar(
            &mods_dir.join("disabledlib-1.0.jar.disabled"),
            &[(
                "fabric.mod.json",
                r#"{"id":"disabledlib","name":"DisabledLib","version":"1.0"}"#,
            )],
        );

        let list = scan(&game_dir, None);
        assert_eq!(list.len(), 1, "禁用文件也应被扫描");
        assert_eq!(list[0].mod_id, "disabledlib", "禁用文件仍需解析 mod_id");
        assert!(!list[0].is_active(), "应以 .disabled 后缀判定为非激活");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    // ── issue #255：多端模组（单 jar 双元数据）按加载器选侧 ──────────────
    // 真实形态（实测 collective-1.20.1-8.53.jar）：同一个 jar 里 fabric.mod.json 声明
    // `depends: fabricloader/fabric/minecraft/java`，而 META-INF/mods.toml 只依赖 minecraft。
    // `fabric` 是 1.19.2 之前旧版 Fabric API 的 mod id，前端刻意不把它当平台 id 过滤
    // （见 modDependencies.ts PLATFORM_PROVIDED_IDS 注释），所以读到 Fabric 侧就会
    // 在 Forge 实例里报出「缺少 fabric 前置」——即 issue #255。

    /// 写入一个「Fabric + Forge 双端」jar：两侧 modId 相同、依赖不同（真实多端模组形态）。
    fn write_dual_jar(mods_dir: &std::path::Path, file_name: &str, mod_id: &str) {
        write_jar(
            &mods_dir.join(file_name),
            &[
                (
                    "fabric.mod.json",
                    &format!(
                        r#"{{"id":"{mod_id}","name":"{mod_id} (Fabric)","version":"1.0",
                        "depends":{{"fabricloader":">=0.12.6","fabric":"*",
                        "minecraft":">=1.20","java":">=17","fabriclib":"*"}}}}"#
                    ),
                ),
                (
                    "META-INF/mods.toml",
                    &format!(
                        r#"modLoader="javafml"
loaderVersion="[47,)"
[[mods]]
modId="{mod_id}"
displayName="Forge Display Name"
version="1.0"
[[dependencies.{mod_id}]]
modId="minecraft"
mandatory=true
versionRange="[1.20,1.21)"
[[dependencies.{mod_id}]]
modId="forgelib"
mandatory=true
versionRange="[2.0,)"
"#
                    ),
                ),
            ],
        );
    }

    #[test]
    fn e2e_forge_instance_reads_forge_side_of_dual_jar() {
        let (game_dir, mods_dir) = temp_game_dir("dual-forge");
        write_dual_jar(&mods_dir, "collective-1.20.1-8.53.jar", "collective");

        let list = scan(&game_dir, Some("forge"));
        let m = find(&list, "collective-1.20.1-8.53.jar");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();

        assert_eq!(m.mod_id, "collective");
        assert!(
            !ids.contains(&"fabric"),
            "Forge 实例不得采用 fabric.mod.json 侧的 `fabric` 依赖（issue #255）: {ids:?}"
        );
        assert!(
            !ids.contains(&"fabricloader") && !ids.contains(&"fabriclib"),
            "Forge 实例不得采用 Fabric 侧依赖: {ids:?}"
        );
        assert!(
            ids.contains(&"minecraft") && ids.contains(&"forgelib"),
            "应采用 mods.toml 侧依赖: {ids:?}"
        );
        assert_eq!(
            m.name, "Forge Display Name",
            "展示字段也应来自 Forge 侧元数据"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_unknown_loader_keeps_fabric_side() {
        // 对照：加载器未知时保持修复前的「Fabric 优先」顺序（不引入新回归）。
        // 本用例同时是「未修复时会失败」的反向锚点：Forge 用例断言不出现 fabric，
        // 本用例断言出现 fabric —— 两者共用同一份 fixture。
        let (game_dir, mods_dir) = temp_game_dir("dual-unknown");
        write_dual_jar(&mods_dir, "collective-1.20.1-8.53.jar", "collective");

        let list = scan(&game_dir, None);
        let m = find(&list, "collective-1.20.1-8.53.jar");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            ids.contains(&"fabric") && ids.contains(&"fabriclib"),
            "未知加载器应保持 Fabric 优先: {ids:?}"
        );
        assert!(!ids.contains(&"forgelib"), "不应读 Forge 侧: {ids:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_forge_instance_falls_back_to_fabric_when_forge_side_absent() {
        // 边界：Forge 实例里放了纯 Fabric 模组（元数据只有 fabric.mod.json）。
        // 按加载器选侧只是调整**优先顺序**，不能让这类 jar 的元数据退化为空。
        let (game_dir, mods_dir) = temp_game_dir("forge-fallback");
        write_jar(
            &mods_dir.join("fabriconly-1.0.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"fabriconly","name":"Fabric Only","version":"1.0",
                    "depends":{"fabriclib":"*"}}"#,
            )],
        );

        let list = scan(&game_dir, Some("forge"));
        let m = find(&list, "fabriconly-1.0.jar");
        assert_eq!(m.mod_id, "fabriconly");
        assert_eq!(m.name, "Fabric Only");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(ids.contains(&"fabriclib"), "应回退解析 Fabric 侧: {ids:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn loader_family_classification() {
        let mk = |loader: Option<&str>| {
            Mods::new(
                reqwest::Client::new(),
                "g".to_string(),
                "1.20.1".to_string(),
                false,
                String::new(),
                None,
                loader.map(str::to_string),
            )
        };
        for l in [
            "forge",
            "neoforge",
            "cleanroom",
            "Forge",
            " NeoForge ",
            "CLEANROOM",
        ] {
            let side = mk(Some(l)).loader_side();
            assert!(
                matches!(side, LoaderSide::Forge | LoaderSide::NeoForge),
                "{l} 应判为 Forge 系，实际 {side:?}"
            );
        }
        // NeoForge 必须与 Forge 区分：其专用条目是 neoforge.mods.toml
        assert_eq!(mk(Some("neoforge")).loader_side(), LoaderSide::NeoForge);
        assert_eq!(mk(Some(" NeoForge ")).loader_side(), LoaderSide::NeoForge);
        assert_eq!(mk(Some("forge")).loader_side(), LoaderSide::Forge);
        assert_eq!(mk(Some("cleanroom")).loader_side(), LoaderSide::Forge);
        for l in [
            "fabric",
            "quilt",
            "legacyfabric",
            "babric",
            "",
            "   ",
            "unknown",
        ] {
            assert_eq!(
                mk(Some(l)).loader_side(),
                LoaderSide::Fabric,
                "{l:?} 应归入 Fabric 侧"
            );
        }
        assert_eq!(
            mk(None).loader_side(),
            LoaderSide::Fabric,
            "未知加载器应保持 Fabric 优先"
        );
        // 缓存身份必须区分三侧（同 jar 在不同加载器下解析结果不同）
        assert_ne!(
            LoaderSide::Forge.cache_tag(),
            LoaderSide::NeoForge.cache_tag()
        );
        assert_ne!(
            LoaderSide::Forge.cache_tag(),
            LoaderSide::Fabric.cache_tag()
        );
    }

    #[test]
    fn e2e_neoforge_instance_prefers_neoforge_metadata() {
        // 评审 sourcery：NeoForge 的专用条目是 neoforge.mods.toml，修复前读的是 mods.toml，
        // 导致依赖与展示字段都来自 Forge 侧。
        let (game_dir, mods_dir) = temp_game_dir("neoforge");
        write_jar(
            &mods_dir.join("dual-1.0.jar"),
            &[
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
loaderVersion="[47,)"
[[mods]]
modId="dual"
displayName="Forge Side"
version="1.0"
[[dependencies.dual]]
modId="forgelib"
mandatory=true
versionRange="[1.0,)"
"#,
                ),
                (
                    "META-INF/neoforge.mods.toml",
                    r#"modLoader="javafml"
loaderVersion="[1,)"
[[mods]]
modId="dual"
displayName="NeoForge Side"
version="2.0"
[[dependencies.dual]]
modId="neolib"
mandatory=true
versionRange="[2.0,)"
"#,
                ),
            ],
        );

        let list = scan(&game_dir, Some("neoforge"));
        let m = find(&list, "dual-1.0.jar");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert_eq!(
            m.name, "NeoForge Side",
            "NeoForge 实例应取 neoforge 侧展示字段"
        );
        assert!(
            ids.contains(&"neolib") && !ids.contains(&"forgelib"),
            "NeoForge 实例应取 neoforge.mods.toml 依赖: {ids:?}"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_empty_fabric_object_falls_back_to_forge_metadata() {
        // CodeRabbit（PR #258）评审：`fabric.mod.json` 为 `{}` 时，原实现只要 JSON 是对象
        // 就返回成功，解析提前停止，mod_id / dependencies 保持为空，有效的 mods.toml
        // 反而不被采纳。空对象没有提供任何可用字段，应视为「未填充」并回退。
        let (game_dir, mods_dir) = temp_game_dir("empty-fabric");
        write_jar(
            &mods_dir.join("emptyobj-1.0.jar"),
            &[
                ("fabric.mod.json", "{}"),
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
loaderVersion="[47,)"
[[mods]]
modId="emptyobj"
displayName="Forge Side"
version="1.0"
[[dependencies.emptyobj]]
modId="forgelib"
mandatory=true
versionRange="[1.0,)"
"#,
                ),
            ],
        );

        let list = scan(&game_dir, None);
        let m = find(&list, "emptyobj-1.0.jar");
        assert_eq!(m.mod_id, "emptyobj", "空对象不应阻止回退到 mods.toml");
        assert_eq!(m.name, "Forge Side");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            ids.contains(&"forgelib"),
            "应从 mods.toml 填充依赖: {ids:?}"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_empty_forge_mods_table_falls_back_to_fabric_metadata() {
        // 对称场景：`[[mods]]` 存在但全空，不提供任何信息；同 jar 的有效
        // fabric.mod.json 应被采纳，而不是被「结构存在即成功」挡掉。
        // 必须用 Forge 实例：只有 Forge 侧顺序才先读 mods.toml（未知/Fabric 侧先读
        // fabric.mod.json，走不到该判定，用例会假通过——实测确认过）。
        let (game_dir, mods_dir) = temp_game_dir("empty-forge");
        write_jar(
            &mods_dir.join("emptyforge-1.0.jar"),
            &[
                ("META-INF/mods.toml", "modLoader=\"javafml\"\n[[mods]]\n"),
                (
                    "fabric.mod.json",
                    r#"{"id":"emptyforge","name":"Fabric Side","version":"1.0",
                        "depends":{"fabriclib":"*"}}"#,
                ),
            ],
        );

        let list = scan(&game_dir, Some("forge"));
        let m = find(&list, "emptyforge-1.0.jar");
        assert_eq!(
            m.mod_id, "emptyforge",
            "空 [[mods]] 不应阻止回退到 fabric 侧"
        );
        assert_eq!(m.name, "Fabric Side");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(ids.contains(&"fabriclib"), "应回退填充依赖: {ids:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_structurally_invalid_metadata_falls_back_to_other_side() {
        // 评审 sourcery：所选侧的条目存在但结构不符（此处 fabric.mod.json 是数组）时，
        // 修复前会直接放弃、跳过有效的 mods.toml；现应回退到另一侧。
        let (game_dir, mods_dir) = temp_game_dir("fallback-struct");
        write_jar(
            &mods_dir.join("legacy-1.0.jar"),
            &[
                ("fabric.mod.json", r#"[{"id":"legacy"}]"#),
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
loaderVersion="[47,)"
[[mods]]
modId="legacy"
displayName="Forge Side"
version="1.0"
[[dependencies.legacy]]
modId="forgelib"
mandatory=true
versionRange="[1.0,)"
"#,
                ),
            ],
        );

        let list = scan(&game_dir, None);
        let m = find(&list, "legacy-1.0.jar");
        assert_eq!(m.mod_id, "legacy", "应从 mods.toml 回退解析出 mod id");
        assert_eq!(m.name, "Forge Side");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(ids.contains(&"forgelib"), "应回退取 Forge 侧依赖: {ids:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_cache_isolates_metadata_between_loader_sides() {
        // 评审 sourcery 指出：`loader_family_classification` 只比较 `cache_tag()` 字符串，
        // 若缓存文件名改回「仅路径」做 key，该用例照样通过——跨加载器复用同一条缓存
        // 也不会被发现。本用例走**真实磁盘缓存**（icon_cache_dir 存在时启用），
        // 按 Forge → Fabric → Forge 的顺序扫描同一个双端 jar，逐次断言取到的是本侧结论。
        let (game_dir, mods_dir) = temp_game_dir("cache-side");
        let cache_dir = game_dir.join("cache");
        write_dual_jar(&mods_dir, "collective-1.20.1-8.53.jar", "collective");

        let (forge_first, hits_first) = scan_with_cache(&game_dir, Some("forge"), &cache_dir);
        assert_eq!(hits_first, 0, "首次扫描不可能命中缓存");
        let m = find(&forge_first, "collective-1.20.1-8.53.jar");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            !ids.contains(&"fabric") && ids.contains(&"forgelib"),
            "Forge 首次扫描应取 Forge 侧: {ids:?}"
        );

        // 换加载器：若两侧共用同一条缓存，这里会读到 Forge 侧结论（fabric 依赖缺失）
        let (fabric, _) = scan_with_cache(&game_dir, Some("fabric"), &cache_dir);
        let mf = find(&fabric, "collective-1.20.1-8.53.jar");
        let fabric_ids: Vec<&str> = mf.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            fabric_ids.contains(&"fabric") && !fabric_ids.contains(&"forgelib"),
            "Fabric 实例不得复用 Forge 侧缓存: {fabric_ids:?}"
        );

        // 回到 Forge：必须仍取 Forge 侧（两侧缓存并存，互不覆盖）
        // 这一扫必须**命中**缓存——否则「结果对」只说明重新解析了一次，隔离与否无从判断
        let (forge_again, hits_again) = scan_with_cache(&game_dir, Some("forge"), &cache_dir);
        assert_eq!(
            hits_again, 1,
            "Forge 二次扫描应命中 1 条缓存（命中为 0 说明缓存没被复用，本用例证明不了隔离）"
        );
        let m2 = find(&forge_again, "collective-1.20.1-8.53.jar");
        let again: Vec<&str> = m2.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(
            again.contains(&"forgelib") && !again.contains(&"fabric"),
            "Forge 缓存不得被 Fabric 扫描覆盖: {again:?}"
        );
        assert_eq!(m2.name, "Forge Display Name", "展示字段同样不得串侧");

        // 断言缓存确实落盘且按侧分文件——否则本用例可能只是「每次都没命中」而假通过
        let mut cache_files: Vec<String> = std::fs::read_dir(&cache_dir)
            .unwrap()
            .flatten()
            .filter_map(|e| e.file_name().to_str().map(str::to_owned))
            .filter(|n| n.ends_with(".json"))
            .collect();
        cache_files.sort();
        assert_eq!(
            cache_files.len(),
            2,
            "两侧应各写 1 条缓存（互不覆盖）: {cache_files:?}"
        );
        assert!(
            cache_files[0].ends_with("-fabric.json") && cache_files[1].ends_with("-forge.json"),
            "缓存文件名必须带侧别标记: {cache_files:?}"
        );

        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_metadata_without_identity_field_falls_back_to_other_side() {
        // 评审 sourcery 指出：所选侧条目「结构对但缺身份字段」时，原判定把它当成已填充，
        // 解析提前停止 —— 这个 jar 既没有 mod_id 也没有依赖，而同 jar 另一侧其实是完整的。
        // 现要求 fabric 侧有 `id`、Forge 侧有 `modId`，否则回退。
        let (game_dir, mods_dir) = temp_game_dir("no-identity");
        write_jar(
            &mods_dir.join("noid-1.0.jar"),
            &[
                // 有 name / version / depends，唯独没有 id —— 原实现判为「可用」
                (
                    "fabric.mod.json",
                    r#"{"schemaVersion":1,"name":"Fabric Side","version":"1.0",
                        "depends":{"fabriclib":"*"}}"#,
                ),
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
loaderVersion="[47,)"
[[mods]]
modId="noid"
displayName="Forge Side"
version="1.0"
[[dependencies.noid]]
modId="forgelib"
mandatory=true
versionRange="[1.0,)"
"#,
                ),
            ],
        );
        // 未知加载器 → 先读 fabric 侧，缺 id 必须回退到 mods.toml
        let list = scan(&game_dir, None);
        let m = find(&list, "noid-1.0.jar");
        assert_eq!(m.mod_id, "noid", "缺 id 的 fabric 侧不得阻止回退");
        assert_eq!(m.name, "Forge Side");
        let ids: Vec<&str> = m.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(ids.contains(&"forgelib"), "应取 Forge 侧依赖: {ids:?}");

        // 对称场景：Forge 侧只有展示字段、没有 modId，而 fabric 侧完整
        let (game_dir2, mods_dir2) = temp_game_dir("no-identity-forge");
        write_jar(
            &mods_dir2.join("noid2-1.0.jar"),
            &[
                (
                    "META-INF/mods.toml",
                    r#"modLoader="javafml"
[[mods]]
displayName="Forge Without Id"
version="1.0"
"#,
                ),
                (
                    "fabric.mod.json",
                    r#"{"id":"noid2","name":"Fabric Side","version":"1.0",
                        "depends":{"fabriclib":"*"}}"#,
                ),
            ],
        );
        let list2 = scan(&game_dir2, Some("forge"));
        let m2 = find(&list2, "noid2-1.0.jar");
        assert_eq!(
            m2.mod_id, "noid2",
            "无 modId 的 mods.toml 应回退到 fabric 侧"
        );
        assert_eq!(m2.name, "Fabric Side");

        let _ = std::fs::remove_dir_all(&game_dir);
        let _ = std::fs::remove_dir_all(&game_dir2);
    }

    #[test]
    fn progress_reaches_total_even_when_an_entry_is_dropped() {
        // 评审 sourcery 指出：解析期间 jar 被替换时该任务的结论被丢弃且不计数，
        // 进度回调会永远停在 total_count 之下（前端进度条卡住）。
        // 现进度按「已处理任务数」递增，与是否采纳结果无关。
        //
        // 「结论被丢弃」这条分支要靠并发替换 jar 才能稳定触发，测试里不可靠；
        // 这里守住能验证的部分：全部正常时进度必须走到 total_count。
        // 丢弃不计数会少走一格，正是下面断言要防的形态。
        let (game_dir, mods_dir) = temp_game_dir("progress");
        write_jar(
            &mods_dir.join("a.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"a","name":"A","version":"1.0"}"#,
            )],
        );
        write_jar(
            &mods_dir.join("b.jar"),
            &[(
                "fabric.mod.json",
                r#"{"id":"b","name":"B","version":"1.0"}"#,
            )],
        );

        let mods = Mods::new(
            reqwest::Client::new(),
            game_dir.to_string_lossy().into_owned(),
            "1.20.1".to_string(),
            false,
            String::new(),
            None,
            None,
        );
        let mut progress: Vec<(i32, i32)> = Vec::new();
        {
            let mut cb = |cur: i32, total: i32| progress.push((cur, total));
            let opt: Option<&mut (dyn FnMut(i32, i32) + Send)> = Some(&mut cb);
            tokio::runtime::Runtime::new()
                .unwrap()
                .block_on(mods.get_mod_list(opt))
                .unwrap();
        }

        let total = progress.last().map(|(_, t)| *t).unwrap_or(0);
        assert_eq!(total, 2, "总数应为 2 个 jar: {progress:?}");
        assert_eq!(
            progress.last().map(|(c, _)| *c),
            Some(2),
            "进度必须走到 total_count（丢弃条目也要计数）: {progress:?}"
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_nested_ids_respect_loader_side() {
        // 评审 sourcery：嵌套 jar 也可能是双端 jar，两侧 id 不同；固定读 Fabric 侧会让
        // Forge 实例把另一端的 id 记进 provides_ids，从而掩盖真实的 Forge 侧依赖。
        let (game_dir, mods_dir) = temp_game_dir("nested-side");
        let nested = test_jar_with_entries(&[
            ("fabric.mod.json", r#"{"id":"fabric.sub"}"#),
            (
                "META-INF/mods.toml",
                "modLoader=\"javafml\"\n[[mods]]\nmodId=\"forge.sub\"\n\n",
            ),
        ]);
        write_container_jar(
            &mods_dir.join("container-1.0.jar"),
            "container",
            &[("META-INF/jars/sub.jar", nested)],
            &[],
        );

        let forge_list = scan(&game_dir, Some("forge"));
        let m = find(&forge_list, "container-1.0.jar");
        assert!(
            m.provides_ids.iter().any(|i| i == "forge.sub"),
            "Forge 实例应记录 Forge 侧嵌套 id: {:?}",
            m.provides_ids
        );
        assert!(
            !m.provides_ids.iter().any(|i| i == "fabric.sub"),
            "Forge 实例不应记录 Fabric 侧嵌套 id: {:?}",
            m.provides_ids
        );

        let fabric_list = scan(&game_dir, Some("fabric"));
        let mf = find(&fabric_list, "container-1.0.jar");
        assert!(
            mf.provides_ids.iter().any(|i| i == "fabric.sub"),
            "Fabric 实例应记录 Fabric 侧嵌套 id: {:?}",
            mf.provides_ids
        );
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn legacy_mcmod_reads_mod_id() {
        let json = r#"[{"modid":"jeresources","name":"Just Enough Resources",
            "version":"0.9.3","dependencies":["JEI"]}]"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "jeresources");
        // mcmod.info 的 dependencies 是加载顺序软依赖 → 不收录
        assert!(info.dependencies.is_empty(), "{:?}", info.dependencies);
    }

    #[test]
    fn legacy_mcmod_multiple_entries_collect_provides_ids() {
        // GTNH 的 unimixins 在 mcmod.info 里打包多条：其余条目的 modid 也是本 jar 提供
        let json = r#"[
            {"modid":"unimixins","name":"UniMixins"},
            {"modid":"gtnhmixins","name":"GTNH Mixins"},
            {"modid":"","name":"empty"}
        ]"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "unimixins");
        assert_eq!(info.provides_ids, vec!["gtnhmixins".to_string()]);
    }

    #[test]
    fn legacy_mcmod_modlist_wrapper_single_entry() {
        // GTNH：gtnhlib / BaublesExpanded 等用 {modListVersion, modList:[...]} 包装
        let json = r#"{
            "modListVersion": 2,
            "modList": [
                {"modid":"gtnhlib","name":"GTNH Lib","version":"0.5.0"}
            ]
        }"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "gtnhlib");
        assert!(info.provides_ids.is_empty());
    }

    #[test]
    fn legacy_mcmod_modlist_wrapper_multiple_entries() {
        // gregtech：modList 里是 gregtech / gregtech_nh / ggfab / bartworks 等多条
        let json = r#"{
            "modListVersion": 2,
            "modList": [
                {"modid":"gregtech","name":"GregTech"},
                {"modid":"gregtech_nh","name":"GTNH"},
                {"modid":"bartworks","name":"BartWorks"}
            ]
        }"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "gregtech");
        assert_eq!(
            info.provides_ids,
            vec!["gregtech_nh".to_string(), "bartworks".to_string()]
        );
    }

    #[test]
    fn legacy_mcmod_single_object_root() {
        let json = r#"{"modid":"single","name":"Single"}"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "single");
    }

    #[test]
    fn legacy_mcmod_tolerates_bare_newline_in_strings() {
        // chisel-2.17.34-GTNH 等 7 个 jar 的 credits 含裸换行
        let json = "[{\"modid\":\"chisel\",\"name\":\"Chisel\",\"credits\":\"first\nsecond\"}]";
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.mod_id, "chisel");
        assert_eq!(info.name, "Chisel");
    }

    #[test]
    fn legacy_annotation_dep_stops_at_control_char() {
        // 注解串 `required-after:ic2\u{1}forestry\u{1}`：\u{1} 是分隔符，不能带进 id
        let mut info = empty_info();
        let jar = test_jar_with_entries(&[
            ("mcmod.info", r#"[{"modid":"m","name":"M"}]"#),
            ("com/x/Mod.class", "x required-after:ic2\u{1}forestry\u{1}"),
        ]);
        let mut archive = ZipArchive::new(Cursor::new(jar)).unwrap();
        let mcmod = read_zip_entry(&mut archive, "mcmod.info")
            .ok()
            .flatten()
            .unwrap();
        parse_mcmod_json(&mut archive, &mcmod, &mut info);
        let ids: Vec<&str> = info
            .dependencies
            .iter()
            .map(|d| d.mod_id.as_str())
            .collect();
        assert_eq!(ids, vec!["ic2"], "{ids:?}");
    }

    #[test]
    fn legacy_dep_spec_trims_trailing_control_chars() {
        let dep = parse_legacy_dep_spec("ic2\u{1}").unwrap();
        assert_eq!(dep.mod_id, "ic2");
    }

    #[test]
    fn compound_mod_id_pipes_become_provides_ids() {
        // BaublesExpanded 的 modid 是 `Baubles|Expanded`，依赖用的是 `baubles`
        let json = r#"[{"modid":"Baubles|Expanded","name":"Baubles Expanded"}]"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        finalize_provides_ids(&mut info);
        assert_eq!(info.mod_id, "Baubles|Expanded");
        let provided: Vec<&str> = info.provides_ids.iter().map(|s| s.as_str()).collect();
        assert_eq!(provided, vec!["Baubles", "Expanded"]);
    }

    #[test]
    fn mod_id_normalization_keeps_first_spelling_and_order() {
        assert_eq!(
            normalize_ids(vec![
                " Alpha ".to_string(),
                "BETA".to_string(),
                "alpha".to_string(),
                " ".to_string(),
                "beta".to_string(),
                "Gamma".to_string(),
            ]),
            ["Alpha", "BETA", "Gamma"]
        );
    }

    #[test]
    fn legacy_mcmod_modlist_not_array_is_ignored() {
        let mut info = empty_info();
        parse_mcmod_json(
            &mut dummy_archive(),
            r#"{"modListVersion":2,"modList":{}}"#,
            &mut info,
        );
        assert!(info.mod_id.is_empty());
        parse_mcmod_json(
            &mut dummy_archive(),
            r#"{"modListVersion":2,"modList":[]}"#,
            &mut info,
        );
        assert!(info.mod_id.is_empty());
    }

    #[test]
    fn legacy_mcmod_required_mods_only_when_use_dependency_information() {
        // useDependencyInformation 缺省 false → requiredMods 被 FML 忽略 → 不收录
        let json = r#"[{"modid":"m","name":"M","requiredMods":["a@[1.0,)"]}]"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert!(info.dependencies.is_empty(), "{:?}", info.dependencies);

        // 显式 true → requiredMods 是硬依赖（缺失即崩溃）
        let json = r#"[{"modid":"m","name":"M","useDependencyInformation":true,
            "requiredMods":["a@[1.0,)"]}]"#;
        let mut info = empty_info();
        parse_mcmod_json(&mut dummy_archive(), json, &mut info);
        assert_eq!(info.dependencies.len(), 1);
        assert_eq!(info.dependencies[0].mod_id, "a");
        assert_eq!(info.dependencies[0].version_range, "[1.0,)");
    }

    #[test]
    fn legacy_annotation_deps_deduped_against_required_mods() {
        // 同一依赖（大小写差异）同时出现在注解与 requiredMods → 只收一条，区间取注解
        let mut info = empty_info();
        let jar = test_jar_with_entries(&[
            (
                "mcmod.info",
                r#"[{"modid":"m","name":"M","useDependencyInformation":true,
                    "requiredMods":["jei@[4.6.0,)"]}]"#,
            ),
            ("com/x/Mod.class", "x required-after:JEI@[4.7.0,); y"),
        ]);
        let mut archive = ZipArchive::new(Cursor::new(jar)).unwrap();
        let mcmod = read_zip_entry(&mut archive, "mcmod.info")
            .ok()
            .flatten()
            .unwrap();
        parse_mcmod_json(&mut archive, &mcmod, &mut info);
        let jei = info
            .dependencies
            .iter()
            .find(|d| d.mod_id.eq_ignore_ascii_case("jei"))
            .expect("注解依赖应被收录");
        assert_eq!(
            jei.version_range, "[4.7.0,)",
            "注解先入列，requiredMods 不覆盖"
        );
        assert_eq!(info.dependencies.len(), 1, "去重后只留一条");
        assert_eq!(info.mod_id, "m");
    }

    #[test]
    fn legacy_annotation_scanner_ignores_soft_ordering_markers() {
        // after:/before: 是加载顺序声明，缺失不崩溃 → 不收录
        let mut info = empty_info();
        let jar = test_jar_with_entries(&[
            ("mcmod.info", r#"[{"modid":"m","name":"M"}]"#),
            (
                "com/x/Mod.class",
                "deps;after:someorder;before:otherorder;required-after:hard",
            ),
        ]);
        let mut archive = ZipArchive::new(Cursor::new(jar)).unwrap();
        let mcmod = read_zip_entry(&mut archive, "mcmod.info")
            .ok()
            .flatten()
            .unwrap();
        parse_mcmod_json(&mut archive, &mcmod, &mut info);
        let ids: Vec<&str> = info
            .dependencies
            .iter()
            .map(|d| d.mod_id.as_str())
            .collect();
        assert_eq!(ids, vec!["hard"], "{ids:?}");
    }

    #[test]
    fn legacy_dep_spec_parses_id_and_range() {
        let dep = parse_legacy_dep_spec("jei@[4.7.0,)").unwrap();
        assert_eq!(dep.mod_id, "jei");
        assert_eq!(dep.version_range, "[4.7.0,)");
        let dep = parse_legacy_dep_spec("mekanism@[1.12.2-9.8.3.390]").unwrap();
        assert_eq!(dep.mod_id, "mekanism");
        assert_eq!(dep.version_range, "[1.12.2-9.8.3.390]");
        let dep = parse_legacy_dep_spec("plain").unwrap();
        assert_eq!(dep.mod_id, "plain");
        assert_eq!(dep.version_range, "");
        let dep = parse_legacy_dep_spec("x@*").unwrap();
        assert_eq!(dep.version_range, "");
        assert!(parse_legacy_dep_spec("").is_none());
        assert!(parse_legacy_dep_spec("@[1.0,)").is_none());
    }

    #[test]
    fn e2e_legacy_forge_mcmod_jar_reports_annotation_dependency() {
        // 核心回归（用户场景）：1.12.2 Forge mod，硬依赖只写在 @Mod 注解里，
        // mcmod.info 的 dependencies 是软列表。修复前 mod_id/dependencies 恒为空
        // → 缺失依赖检测对该世代完全失效。
        let (game_dir, mods_dir) = temp_game_dir("legacy-forge");
        write_jar(
            &mods_dir.join("JustEnoughResources-0.9.3.jar"),
            &[
                (
                    "mcmod.info",
                    r#"[{"modid":"jeresources","name":"Just Enough Resources",
                        "version":"0.9.3","dependencies":["JEI"]}]"#,
                ),
                (
                    "jeresources/JEResources.class",
                    "trailing.required-after:jei@[4.7.0,);required-after:forge@[14.23.5.2779,);",
                ),
            ],
        );
        write_jar(
            &mods_dir.join("VoxelMap-1.9.28.jar"),
            &[(
                "mcmod.info",
                r#"[{"modid":"voxelmap","name":"VoxelMap","version":"1.9.28",
                    "dependencies":[]}]"#,
            )],
        );

        let list = scan(&game_dir, None);
        let jer = find(&list, "JustEnoughResources-0.9.3.jar");
        assert_eq!(jer.mod_id, "jeresources");
        let ids: Vec<&str> = jer.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert!(ids.contains(&"jei"), "注解硬依赖必须解析: {ids:?}");
        assert!(ids.contains(&"forge"), "{ids:?}");
        assert!(!ids.contains(&"JEI"), "软依赖列表不得混入: {ids:?}");
        assert_eq!(find(&list, "VoxelMap-1.9.28.jar").dependencies.len(), 0);
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    #[test]
    fn e2e_legacy_mekanism_required_mods_only() {
        // Mekanism 1.12.2：useDependencyInformation=true，requiredMods 只有 forge
        //（恒被加载器满足）；12 项 dependencies 是可选软依赖，收了会大面积误报。
        let (game_dir, mods_dir) = temp_game_dir("legacy-mek");
        write_jar(
            &mods_dir.join("Mekanism-1.12.2.jar"),
            &[(
                "mcmod.info",
                r#"[{"modid":"mekanism","name":"Mekanism","version":"9.8.3.390",
                    "useDependencyInformation":true,
                    "requiredMods":["forge@[14.23.5.2768,)"],
                    "dependencies":["redstoneflux","mcmultipart","jei",
                        "buildcraftcore","ic2","computercraft"]}]"#,
            )],
        );
        let list = scan(&game_dir, None);
        let mek = find(&list, "Mekanism-1.12.2.jar");
        assert_eq!(mek.mod_id, "mekanism");
        let ids: Vec<&str> = mek.dependencies.iter().map(|d| d.mod_id.as_str()).collect();
        assert_eq!(ids, vec!["forge"], "只收 requiredMods: {ids:?}");
        let _ = std::fs::remove_dir_all(&game_dir);
    }

    /// 把 (条目名, 内容) 写成内存 zip 字节（单元测试用）。
    fn test_jar_with_entries(entries: &[(&str, &str)]) -> Vec<u8> {
        use std::io::Write;
        let mut buf = Vec::new();
        {
            let mut w = zip::ZipWriter::new(Cursor::new(&mut buf));
            let opts: zip::write::SimpleFileOptions = zip::write::SimpleFileOptions::default();
            for (name, content) in entries {
                w.start_file(*name, opts).unwrap();
                w.write_all(content.as_bytes()).unwrap();
            }
            w.finish().unwrap();
        }
        buf
    }

    #[test]
    fn e2e_jar_without_dependency_metadata_is_not_an_error() {
        // 异常/边界：无 fabric.mod.json / mods.toml 的 jar → 不报错，deps 为空，
        // 名称回退文件名，id 保持空串（不伪造）。
        let (game_dir, mods_dir) = temp_game_dir("nodeps");
        write_jar(
            &mods_dir.join("mystery-1.0.jar"),
            &[("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\n")],
        );

        let list = scan(&game_dir, None);
        assert_eq!(list.len(), 1, "无元数据 jar 仍应列出");
        assert!(list[0].dependencies.is_empty(), "无依赖声明 → 空列表");
        assert!(list[0].mod_id.is_empty(), "无法解析 id → 空串（不伪造）");
        assert_eq!(list[0].name, "mystery-1.0", "名称回退文件名主干");
        let _ = std::fs::remove_dir_all(&game_dir);
    }
}
