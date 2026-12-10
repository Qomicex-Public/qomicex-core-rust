// Copyright (C) 2026 Qomicex Launcher Contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Modrinth API：搜索 / 项目详情 / 版本 / 哈希反查 / 标签（B13）
//!
//! 对应源文件：`Services/Expansion/Modrinth/ModrinthBase.cs`（160 行，internal class ModrinthBase : IModrinthSource）。
//! 契约：`src/api/expansion.rs` 的 `ModrinthSource` trait（9 方法，B3 定案）。
//! 模型：`src/models/expansion/modrinth.rs`（B1 全量移植）。
//!
//! 端点清单（URL 模板/查询参数/JSON 字段逐字保留，改一个字符请求即失败）：
//! - GET  `{base}v2/search?query={q}&facets={...}&limit={n}&offset={n}&index={index}`
//! - GET  `{base}v2/project/{id}`
//! - GET  `{base}v2/project/{id}/version`
//! - GET  `{base}v2/version/{id}`
//! - POST `{base}v2/version_files`（body：`{"hashes":[...],"algorithm":"sha1"}`，源 VersionFilesRequest）
//! - GET  `{base}v3/tag/category` / `{base}v2/tag/loader` / `{base}v2/tag/project_type`
//!
//! 依赖类说明（源同目录 6 个派生类 Mods/DataPacks/Modpacks/ResourcePacks/Shaders/Worlds.cs）：
//! **不移植为独立类型** —— 它们仅把 `SearchAsync` 的 `projectType` 固化为常量后转调基类，
//! Rust 侧该语义由 `search()` 的 `project_type` 参数 + `models::expansion::modrinth::project_type`
//! 常量承载（调用方显式传入）。各派生类固化值：Mods="mod"、DataPacks="datapack"、
//! Modpacks="modpack"、ResourcePacks="resourcepack"、Shaders="shader"、Worlds="mod"
//! （⚠️ 源 Worlds.cs 固化值同为 "mod"，与 Mods 相同，按源保留）。
//!
//! 差异说明：
//! - User-Agent：源 ModrinthBase 自身不设置——共享 HttpClient 的 DefaultRequestHeaders.UserAgent
//!   由 GameCoreBuilder.Build() 从 CoreOptions.UserAgent 注入（Modrinth API 要求）；
//!   Rust 侧共享 reqwest::Client 由 builder 统一构造（builder 设 .user_agent() 则全部请求自动携带）。
//!   本类仅添加 Accept: application/json（源 DefaultRequestHeaders.Accept）——reqwest 无法
//!   事后修改已注入 client 的默认头 → 逐请求设置，语义等价。
//! - 错误映射：网络/JSON/非 2xx → Error::Http（源 HttpRequestException/JsonException，
//!   B6 先例 services/version/manifest.rs）；参数校验（Argument*/OutOfRange）→ Error::Params；
//!   源反序列化 null 抛 InvalidOperationException 与 JsonException 语义合并（均 → Error::Http）。
//! - ⚠️ 源 GetProjectVersionInfoAsync 内的转换引用 ModrinthVersionInfo 不存在的成员且
//!   Files 类型不匹配（List<ModrinthFile> vs List<VersionFileInfo>）——属源编译错误，
//!   本文件按"可用字段保真 + 缺失字段取默认"移植，见 to_project_version_info。
//! - `get_project_versions_from_hashes` 的返回顺序不保证（源 Dictionary.Values 插入序，
//!   非 API 契约）；Rust HashMap 无序 → into_values()。

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use async_trait::async_trait;

use crate::api::expansion::ModrinthSource;
use crate::error::Error;
use crate::models::expansion::modrinth::{
    FileHashes, ModrinthFile, ModrinthTag, ModrinthVersionInfo, ProjectInfo, ProjectVersionInfo,
    SearchResult, VersionFileInfo, VersionFilesRequest, VersionFilesUpdateRequest, VersionInfo,
};

/// 默认基础 URL（源：`private const string DefaultBaseUrl`，逐字保留）
const DEFAULT_BASE_URL: &str = "https://api.modrinth.com/";

/// 空标签表与上游失败结果的短重试窗口（旧主仓实现同为 60 秒）。
const RETRY_WINDOW: Duration = Duration::from_secs(60);

/// 缓存文件包装（带写入时刻与请求结果）。旧版本缓存为裸数组，解析失败即视为未命中。
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct CachedPayload {
    /// 写入时刻（Unix 秒）
    fetched_at_unix: i64,
    /// 上游请求是否成功（`false` 时在短窗口内抑制重试）
    ok: bool,
    /// 原始响应文本（`ok = false` 时为空）
    body: String,
}

/// 缓存查找结果
enum CachedLookup {
    /// 未过期，返回缓存的响应文本
    Hit(String),
    /// 失败结果仍在抑制窗口内
    Suppressed,
    /// 无缓存 / 已过期 / 无法解析
    Miss,
}

/// 当前 Unix 秒（时钟早于纪元时取 0，作为过期缓存处理）
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// 响应体是否为空标签列表（`[]`、`null` 或非数组均视为空）
fn is_empty_tag_list(body: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(serde_json::Value::Array(items)) => items.is_empty(),
        _ => true,
    }
}

/// Modrinth 数据源基类（源：`internal class ModrinthBase : IModrinthSource`）。
///
/// 提供 Modrinth 平台的项目搜索、项目/版本详情、哈希反查与标签列表查询。
pub(crate) struct ModrinthBase {
    /// 共享 HTTP 客户端（源：`_http` HttpClient）
    http: reqwest::Client,
    /// 基础 URL（源：`_baseUrl`，构造时 `(baseUrl ?? Default).TrimEnd('/') + "/"`）
    base_url: String,
    /// 磁盘缓存目录（源无对应；`None` = 不缓存）
    cache_dir: Option<PathBuf>,
    /// 缓存有效期（源：`CoreOptions.CacheExpiry`）
    cache_ttl: Duration,
}

impl ModrinthBase {
    /// 创建数据源（源：构造函数 `ModrinthBase(HttpClient http, string? baseUrl = null)`）。
    ///
    /// `base_url` 为 `None` 时使用默认地址（Rust 无默认参数，C# 默认参数 → Option）；
    /// 尾斜杠规范化 `TrimEnd('/') + "/"` 按源保留。
    ///
    /// User-Agent 说明：源此处仅添加 `Accept: application/json`（对应本实现逐请求
    /// 添加 Accept 头）；User-Agent 由共享 client 承载（源 builder 注入 CoreOptions.UserAgent）。
    pub(crate) fn new(http: reqwest::Client, base_url: Option<String>) -> Self {
        let base_url = base_url.unwrap_or_else(|| DEFAULT_BASE_URL.to_string());
        Self {
            http,
            base_url: base_url.trim_end_matches('/').to_string() + "/",
            cache_dir: None,
            cache_ttl: Duration::ZERO,
        }
    }

    /// 配置磁盘缓存（源无对应；`cache_dir` 为 `None` 时行为不变）。
    pub(crate) fn with_cache(mut self, cache_dir: Option<PathBuf>, cache_ttl: Duration) -> Self {
        self.cache_dir = cache_dir;
        self.cache_ttl = cache_ttl;
        self
    }

    /// 缓存文件路径（`cache_dir` 为 `None` 时无缓存文件）。
    fn cache_path(&self, cache_key: &str) -> Option<PathBuf> {
        self.cache_dir
            .as_ref()
            .map(|dir| dir.join("modrinth").join(format!("{cache_key}.json")))
    }

    /// 读取缓存并按三种 TTL 判定新鲜度：
    /// - 成功且列表非空 → `cache_ttl`
    /// - 成功但列表为空 → `min(cache_ttl, 60s)`，避免上游一次空响应锁死选项
    /// - 失败结果 → 60s 内直接抑制，不回源
    ///
    /// 文件不存在、解析失败（含旧版裸数组格式）或已过期 → 未命中。
    fn lookup_cache(&self, cache_key: &str) -> CachedLookup {
        let Some(path) = self.cache_path(cache_key) else {
            return CachedLookup::Miss;
        };
        let Ok(text) = std::fs::read_to_string(&path) else {
            return CachedLookup::Miss;
        };
        let Ok(payload) = serde_json::from_str::<CachedPayload>(&text) else {
            return CachedLookup::Miss;
        };
        let now = now_unix();
        if payload.fetched_at_unix > now {
            return CachedLookup::Miss;
        }
        let age = Duration::from_secs((now - payload.fetched_at_unix) as u64);
        if !payload.ok {
            return if age < RETRY_WINDOW {
                CachedLookup::Suppressed
            } else {
                CachedLookup::Miss
            };
        }
        let ttl = if is_empty_tag_list(&payload.body) {
            self.cache_ttl.min(RETRY_WINDOW)
        } else {
            self.cache_ttl
        };
        if age < ttl {
            CachedLookup::Hit(payload.body)
        } else {
            CachedLookup::Miss
        }
    }

    /// 原子写缓存：先写 `<key>.json.tmp` 再 `rename` 覆盖目标，
    /// 避免进程中断留下截断 JSON。写失败只告警并清理临时文件。
    fn write_cache(&self, cache_key: &str, ok: bool, body: &str) {
        let Some(path) = self.cache_path(cache_key) else {
            return;
        };
        let payload = CachedPayload {
            fetched_at_unix: now_unix(),
            ok,
            body: body.to_string(),
        };
        let text = match serde_json::to_string(&payload) {
            Ok(text) => text,
            Err(e) => {
                eprintln!("Modrinth 缓存序列化失败（{}）：{e}", path.display());
                return;
            }
        };
        let mut tmp_name = path.clone().into_os_string();
        tmp_name.push(".tmp");
        let tmp_path = PathBuf::from(tmp_name);
        let written = path
            .parent()
            .map_or_else(
                || Err(std::io::Error::other("缓存路径无父目录")),
                std::fs::create_dir_all,
            )
            .and_then(|()| std::fs::write(&tmp_path, &text))
            .and_then(|()| std::fs::rename(&tmp_path, &path));
        if let Err(e) = written {
            eprintln!("Modrinth 缓存写入失败（{}）：{e}", path.display());
            let _ = std::fs::remove_file(&tmp_path);
        }
    }

    /// 取 JSON：命中且可解析则直接用；缓存内容损坏视为未命中回源；
    /// 失败抑制窗口内直接返回错误，不请求网络。
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        cache_key: &str,
        url: &str,
    ) -> Result<T, Error> {
        match self.lookup_cache(cache_key) {
            CachedLookup::Hit(body) => {
                if let Ok(value) = serde_json::from_str(&body) {
                    return Ok(value);
                }
            }
            CachedLookup::Suppressed => {
                return Err(Error::Http {
                    message: format!(
                        "Modrinth 上游近期请求失败，{} 秒内跳过重试",
                        RETRY_WINDOW.as_secs()
                    ),
                    status: None,
                    source: None,
                });
            }
            CachedLookup::Miss => {}
        }
        self.fetch_json(cache_key, url).await
    }

    /// 请求网络；成功写 `ok: true`，失败写 `ok: false`（短窗口内抑制重试）后返回原错误。
    async fn fetch_json<T: serde::de::DeserializeOwned>(
        &self,
        cache_key: &str,
        url: &str,
    ) -> Result<T, Error> {
        let body = match self.get_data(url).await {
            Ok(body) => body,
            Err(e) => {
                self.write_cache(cache_key, false, "");
                return Err(e);
            }
        };
        self.write_cache(cache_key, true, &body);
        serde_json::from_str(&body).map_err(json_err)
    }

    /// GET 请求并返回响应体文本（源：`GetDataAsync`）。
    ///
    /// URL 前缀逻辑按源逐字保留：不以 `http` 开头时拼上 `_baseUrl`（本类调用点均
    /// 已带 baseUrl 前缀，该分支实际不触发，但语义保留）；非 2xx 按 .NET
    /// `EnsureSuccessStatusCode` 的 HttpRequestException 消息报错。
    async fn get_data(&self, url: &str) -> Result<String, Error> {
        let url = if url.starts_with("http") {
            url.to_string()
        } else {
            format!("{}{}", self.base_url, url)
        };

        let resp = self
            .http
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(http_err)?;
        let status = resp.status();
        let body = resp.text().await.map_err(http_err)?;

        if !status.is_success() {
            return Err(Error::Http {
                message: format!(
                    "Response status code does not indicate success: {} ({}).",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("")
                ),
                status: None,
                source: None,
            });
        }
        Ok(body)
    }

    /// POST JSON 请求并返回响应体文本（源：`PostDataAsync`）。
    ///
    /// Content-Type 固定 `application/json` + UTF-8（源 StringContent(jsonData, Encoding.UTF8,
    /// "application/json")）；URL 前缀与错误处理同 `get_data`。
    async fn post_data(&self, url: &str, json_data: &str) -> Result<String, Error> {
        let url = if url.starts_with("http") {
            url.to_string()
        } else {
            format!("{}{}", self.base_url, url)
        };

        let resp = self
            .http
            .post(&url)
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(json_data.to_string())
            .send()
            .await
            .map_err(http_err)?;
        let status = resp.status();
        let body = resp.text().await.map_err(http_err)?;

        if !status.is_success() {
            return Err(Error::Http {
                message: format!(
                    "Response status code does not indicate success: {} ({}).",
                    status.as_u16(),
                    status.canonical_reason().unwrap_or("")
                ),
                status: None,
                source: None,
            });
        }
        Ok(body)
    }

    /// 获取标签列表（源：`GetTagsAsync(string tagType)`）。
    ///
    /// 空/空白 tagType → Error::Params（源 ArgumentException.ThrowIfNullOrEmpty）；
    /// 响应为标签对象列表，null → 空列表（源 `?? []`）。
    /// `api_version` 指定端点版本（`v2` / `v3`），缓存 key 不带版本号，
    /// 切换端点不使旧缓存失效。
    async fn get_tags_at(
        &self,
        api_version: &str,
        tag_type: &str,
    ) -> Result<Vec<ModrinthTag>, Error> {
        if tag_type.is_empty() {
            return Err(Error::Params {
                message: format!(
                    "tagType 不能为空（源 ArgumentException.ThrowIfNullOrEmpty，参数 {tag_type}）"
                ),
                source: None,
            });
        }

        let list: Option<Vec<ModrinthTag>> = self
            .get_json(
                &format!("tags-{tag_type}"),
                &format!("{}{api_version}/tag/{}", self.base_url, tag_type),
            )
            .await?;
        Ok(list.unwrap_or_default())
    }
}

#[async_trait]
impl ModrinthSource for ModrinthBase {
    /// 搜索项目（源：`SearchAsync`）。
    ///
    /// URL 构造逐字保留：`v2/search?query={q}` + 可选 facets（project_type /
    /// categories / loaders / game_version，其中 loaders 源同样使用 `categories:` 前缀——
    /// Modrinth API 加载器筛选本就归入 categories facet，按源保留）+
    /// `&limit={pageSize}&offset={page * pageSize}&index={index}`；
    /// 参数编码对应 .NET Uri.EscapeDataString（RFC 3986 unreserved，见 escape_data_string）。
    ///
    /// 校验按源：pageSize 为负 → Error::Params（源 ArgumentOutOfRangeException.ThrowIfNegative）；
    /// pageSize > 100 → Error::Params（源 ArgumentOutOfRangeException，"每页数量最大 100"）。
    async fn search(
        &self,
        query: &str,
        project_type: Option<&str>,
        game_version: Option<&str>,
        categories: Option<&[String]>,
        loaders: Option<&[String]>,
        index: &str,
        page: i32,
        page_size: i32,
    ) -> Result<SearchResult, Error> {
        if page_size < 0 {
            return Err(Error::Params {
                message: format!(
                    "pageSize 不能为负数（源 ArgumentOutOfRangeException.ThrowIfNegative，参数 pageSize={page_size}）"
                ),
                source: None,
            });
        }
        if page_size > 100 {
            return Err(Error::Params {
                message: "每页数量最大 100".to_string(),
                source: None,
            });
        }

        let mut url = format!(
            "{}v2/search?query={}",
            self.base_url,
            escape_data_string(query)
        );

        let mut facets: Vec<String> = Vec::new();
        if let Some(pt) = project_type {
            if !pt.is_empty() {
                facets.push(format!("[\"project_type:{}\"]", escape_data_string(pt)));
            }
        }
        if let Some(cats) = categories {
            for c in cats {
                facets.push(format!("[\"categories:{}\"]", escape_data_string(c)));
            }
        }
        if let Some(loads) = loaders {
            for l in loads {
                facets.push(format!("[\"categories:{}\"]", escape_data_string(l)));
            }
        }
        if let Some(gv) = game_version {
            if !gv.is_empty() {
                facets.push(format!("[\"versions:{}\"]", escape_data_string(gv)));
            }
        }
        if !facets.is_empty() {
            let joined = format!("[{}]", facets.join(","));
            url.push_str(&format!("&facets={}", escape_data_string(&joined)));
        }

        url.push_str(&format!(
            "&limit={page_size}&offset={}&index={}",
            page * page_size,
            escape_data_string(index)
        ));

        let body = self.get_data(&url).await?;
        serde_json::from_str(&body).map_err(|e| Error::Http {
            message: "搜索结果反序列化失败".to_string(),
            status: None,
            source: Some(Box::new(e)),
        })
    }

    /// 获取项目详情（源：`GetProjectInfoAsync`）。
    ///
    /// 空/空白 projectId → Error::Params（源 ArgumentException.ThrowIfNullOrEmpty）；
    /// 反序列化失败 → Error::Http（源 null 时抛 InvalidOperationException"项目信息反序列化失败"）。
    async fn get_project_info(&self, project_id: &str) -> Result<ProjectInfo, Error> {
        if project_id.is_empty() {
            return Err(Error::Params {
                message: "projectId 不能为空（源 ArgumentException.ThrowIfNullOrEmpty）"
                    .to_string(),
                source: None,
            });
        }

        let body = self
            .get_data(&format!(
                "{}v2/project/{}",
                self.base_url,
                escape_data_string(project_id)
            ))
            .await?;
        serde_json::from_str(&body).map_err(|e| Error::Http {
            message: "项目信息反序列化失败".to_string(),
            status: None,
            source: Some(Box::new(e)),
        })
    }

    /// 获取项目全部版本信息（源：`GetProjectVersionInfoAsync`）。
    ///
    /// 响应为 ModrinthVersionInfo 列表（源 ListVersionInfo 上下文），逐项转换为
    /// ProjectVersionInfo（源 `v => new ProjectVersionInfo(...)`）。
    ///
    /// ⚠️ 源 C# 转换引用了 ModrinthVersionInfo 不存在的成员（v.GameVersionIds /
    /// v.Changelog / v.PublishedAt / v.DownloadCount / v.DependenciesInfos）且 v.Files
    /// 类型（List<ModrinthFile>）与目标 Files（List<VersionFileInfo>）不匹配——
    /// 属源编译错误；本文件按字段语义保真映射，缺失字段取 None/0（见
    /// `to_project_version_info` 各 ⚠️ 标注）。
    async fn get_project_version_info(
        &self,
        project_id: &str,
    ) -> Result<Vec<ProjectVersionInfo>, Error> {
        if project_id.is_empty() {
            return Err(Error::Params {
                message: "projectId 不能为空（源 ArgumentException.ThrowIfNullOrEmpty）"
                    .to_string(),
                source: None,
            });
        }

        let body = self
            .get_data(&format!(
                "{}v2/project/{}/version",
                self.base_url,
                escape_data_string(project_id)
            ))
            .await?;
        let list: Option<Vec<ModrinthVersionInfo>> =
            serde_json::from_str(&body).map_err(json_err)?;
        Ok(list
            .unwrap_or_default()
            .into_iter()
            .map(to_project_version_info)
            .collect())
    }

    /// 获取单个版本详情（源：`GetVersionInfoAsync`）。
    ///
    /// 空/空白 versionId → Error::Params（源 ArgumentException.ThrowIfNullOrEmpty）；
    /// 返回 `models::expansion::modrinth::VersionInfo`（C# VersionInfo；
    /// 契约 api/expansion.rs 中别名 ModrinthVersionInfo 即该类型）。
    async fn get_version_info(&self, version_id: &str) -> Result<VersionInfo, Error> {
        if version_id.is_empty() {
            return Err(Error::Params {
                message: "versionId 不能为空（源 ArgumentException.ThrowIfNullOrEmpty）"
                    .to_string(),
                source: None,
            });
        }

        let body = self
            .get_data(&format!(
                "{}v2/version/{}",
                self.base_url,
                escape_data_string(version_id)
            ))
            .await?;
        serde_json::from_str(&body).map_err(|e| Error::Http {
            message: "版本信息反序列化失败".to_string(),
            status: None,
            source: Some(Box::new(e)),
        })
    }

    /// 通过哈希值反查项目版本信息（源：`GetProjectVersionsFromHashesAsync`）。
    ///
    /// 委托 `get_project_versions_from_hashes_dict` 后取全部值
    /// （源 `dict.Values.ToList()`）。⚠️ 返回顺序不保证——源为 Dictionary 插入序，
    /// Rust HashMap 无序（非 API 契约，不影响语义）。
    async fn get_project_versions_from_hashes(
        &self,
        hashes: &[String],
    ) -> Result<Vec<ProjectVersionInfo>, Error> {
        Ok(self
            .get_project_versions_from_hashes_dict(hashes)
            .await?
            .into_values()
            .collect())
    }

    /// 通过哈希值反查项目版本信息，返回 版本ID → 版本信息 映射
    /// （源：`GetProjectVersionsFromHashesDictAsync`）。
    ///
    /// POST `v2/version_files`，body 为 VersionFilesRequest（源 VersionFilesRequest：
    /// `{"hashes":[...],"algorithm":"sha1"}`，algorithm 为 C# 默认参数值，模型 serde 默认承载）；
    /// 响应为 哈希 → ModrinthVersionInfo 映射（源 DictionaryStringModrinthVersionInfo 上下文），
    /// 逐项转换为 ProjectVersionInfo（Changelog=null / DownloadCount=0 / VersionType=null /
    /// Files=null / DependenciesInfos=null 为源显式传值，非缺失）；
    /// 响应为 null → 空映射（源 `if (dict == null) return [];`）。
    async fn get_project_versions_from_hashes_dict(
        &self,
        hashes: &[String],
    ) -> Result<HashMap<String, ProjectVersionInfo>, Error> {
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }

        let request = VersionFilesRequest {
            hashes: hashes.to_vec(),
            algorithm: "sha1".to_string(),
        };
        let json_data = serde_json::to_string(&request).map_err(|e| Error::Http {
            message: "版本文件反查请求序列化失败".to_string(),
            status: None,
            source: Some(Box::new(e)),
        })?;

        let body = self
            .post_data(&format!("{}v2/version_files", self.base_url), &json_data)
            .await?;
        // 源先反序列化为可空字典，null → 空映射 → 以 Option<HashMap> 承载
        let dict: Option<HashMap<String, ModrinthVersionInfo>> =
            serde_json::from_str(&body).map_err(json_err)?;

        Ok(dict
            .unwrap_or_default()
            .into_iter()
            .map(|(hash, v)| (hash, to_project_version_info_from_hash(v)))
            .collect())
    }

    /// 通过哈希值反查匹配指定加载器/游戏版本的最新版本，返回 哈希 → 最新版本 映射
    /// （源 C# 无对应方法，为批次更新检查新增；POST `v2/version_files/update`）。
    ///
    /// body 为 VersionFilesUpdateRequest：`{"hashes":[...],"algorithm":"sha1",
    /// "loaders":[...],"game_versions":[...]}`（空数组表示不限）；
    /// 响应为 哈希 → VersionInfo 映射；响应为 null → 空映射。
    async fn get_latest_versions_from_hashes(
        &self,
        hashes: &[String],
        loaders: &[String],
        game_versions: &[String],
    ) -> Result<HashMap<String, VersionInfo>, Error> {
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }

        let request = VersionFilesUpdateRequest {
            hashes: hashes.to_vec(),
            algorithm: "sha1".to_string(),
            loaders: loaders.to_vec(),
            game_versions: game_versions.to_vec(),
        };
        let json_data = serde_json::to_string(&request).map_err(|e| Error::Http {
            message: "最新版本反查请求序列化失败".to_string(),
            status: None,
            source: Some(Box::new(e)),
        })?;

        let body = self
            .post_data(
                &format!("{}v2/version_files/update", self.base_url),
                &json_data,
            )
            .await?;
        // 源先反序列化为可空字典，null → 空映射 → 以 Option<HashMap> 承载
        let dict: Option<HashMap<String, VersionInfo>> =
            serde_json::from_str(&body).map_err(json_err)?;
        Ok(dict.unwrap_or_default())
    }

    /// 获取分类标签列表（源：`GetCategoriesAsync` → `GetTagsAsync("category")`）。
    ///
    /// 端点用 v3（主仓生产在用，字段比 v2 更全：带 `slug` / `project_type`）；
    /// 缓存 key 仍为 `tags-category`。
    async fn get_categories(&self) -> Result<Vec<ModrinthTag>, Error> {
        self.get_tags_at("v3", "category").await
    }

    /// 获取加载器标签列表（源：`GetLoadersAsync` → `GetTagsAsync("loader")`）。
    async fn get_loaders(&self) -> Result<Vec<ModrinthTag>, Error> {
        self.get_tags_at("v2", "loader").await
    }

    /// 获取项目类型标签列表（源：`GetProjectTypesAsync`）。
    ///
    /// 响应为字符串列表（源 ListString 上下文），逐项包装为
    /// `ModrinthTag(name, icon: null, description: null)`（源
    /// `new ModrinthTag(t, null, null)`）；null → 空列表（源 `?? []`）。
    async fn get_project_types(&self) -> Result<Vec<ModrinthTag>, Error> {
        let string_tags: Option<Vec<String>> = self
            .get_json(
                "project-types",
                &format!("{}v2/tag/project_type", self.base_url),
            )
            .await?;
        Ok(string_tags
            .unwrap_or_default()
            .into_iter()
            .map(|t| ModrinthTag {
                name: t,
                icon: None,
                description: None,
                slug: None,
                project_type: None,
                supported_project_types: Vec::new(),
            })
            .collect())
    }
}

/// ModrinthVersionInfo → ProjectVersionInfo 转换
/// （源：`GetProjectVersionInfoAsync` 内 `v => new ProjectVersionInfo(...)`）。
///
/// ⚠️ 源 C# 引用 ModrinthVersionInfo 不存在的成员（见 trait 方法注释），按可用字段保真：
/// - `changelog` → None（源 v.Changelog 不存在）
/// - `download_count` → 0（源 v.DownloadCount 不存在）
/// - `version_type` → None（源显式传 null）
/// - `dependencies_infos` → `v.dependencies` 直映（Rust 模型已补 dependencies 字段，
///   供前置模组/依赖解析使用；源虽不映射，但 API 恒携带依赖）
/// - `files` → 跨类型转换（源 List<ModrinthFile> vs List<VersionFileInfo> 不匹配，
///   属源编译错误；转换规则见 modrinth_file_to_version_file_info）
fn to_project_version_info(v: ModrinthVersionInfo) -> ProjectVersionInfo {
    ProjectVersionInfo {
        id: v.id,
        project_id: v.project_id,
        name: v.name,
        version_number: v.version_number,
        game_version_ids: v.game_versions,
        loaders: v.loaders,
        changelog: None, // ⚠️ UNMAPPED：源 ModrinthVersionInfo 无 changelog 字段
        published_at: v.date_published,
        download_count: 0, // ⚠️ UNMAPPED：源 ModrinthVersionInfo 无 downloads 字段
        version_type: None,
        files: v.files.map(|files| {
            files
                .into_iter()
                .map(modrinth_file_to_version_file_info)
                .collect()
        }),
        dependencies_infos: v.dependencies,
    }
}

/// ModrinthVersionInfo → ProjectVersionInfo 转换（哈希反查路径）
/// （源：`GetProjectVersionsFromHashesDictAsync` 内 `kv => new ProjectVersionInfo(...)`，
/// 源显式传 null/0 的字段原样保留，无缺失项）。
fn to_project_version_info_from_hash(v: ModrinthVersionInfo) -> ProjectVersionInfo {
    ProjectVersionInfo {
        id: v.id,
        project_id: v.project_id,
        name: v.name,
        version_number: v.version_number,
        game_version_ids: v.game_versions,
        loaders: v.loaders,
        changelog: None,
        published_at: v.date_published,
        download_count: 0,
        version_type: None,
        // ⚠️ 源 C# 在此路径显式 Files=null；Rust 保留 files，供 mrpack 导出等
        //    哈希反查场景取下载 URL/大小/哈希（mods.rs 更新检查只取 id/project_id，
        //    不受影响）。
        files: v.files.map(|files| {
            files
                .into_iter()
                .map(modrinth_file_to_version_file_info)
                .collect()
        }),
        dependencies_infos: None,
    }
}

/// ModrinthFile → VersionFileInfo 转换。
///
/// ⚠️ 仅源 `GetProjectVersionInfoAsync` 路径需要（v.Files 类型不匹配属源编译错误）：
/// 按字段名/语义取可提取部分——filename/url 直映；hashes 从 哈希算法→值 键值表
/// 提取 sha1/sha512（源 FileHashes 结构）；size/is_primary 源 C# ModrinthFile 缺失
/// （有损），Rust 模型已补字段（缺失按 0/false）。
fn modrinth_file_to_version_file_info(f: ModrinthFile) -> VersionFileInfo {
    VersionFileInfo {
        filename: f.filename,
        download_url: f.url,
        size: f.size.unwrap_or(0),
        is_primary: f.primary.unwrap_or(false),
        file_type: None,
        hashes: f.hashes.map(|h| FileHashes {
            sha1: h.get("sha1").cloned(),
            sha512: h.get("sha512").cloned(),
        }),
    }
}

/// 对应 .NET `Uri.EscapeDataString`：仅保留 RFC 3986 unreserved 字符
/// （ALPHA / DIGIT / `-` / `.` / `_` / `~`），其余按 UTF-8 字节 %XX 转义。
/// 与 Modrinth API 兼容性关键：facets 的 `[` `]` `"` `:` `,` 均被转义
/// （.NET 侧同样转义），若改用手写拼接或 form_urlencoded（`+` 编码空格）请求即失败。
fn escape_data_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// 网络错误映射（源：HttpRequestException → Error::Http，消息格式沿用既有惯例）
fn http_err(e: reqwest::Error) -> Error {
    Error::Http {
        message: format!("HTTP 请求失败: {e}"),
        status: None,
        source: Some(Box::new(e)),
    }
}

/// JSON 解析错误映射（源：JsonException → Error::Http，B6 先例 services/version/manifest.rs）
fn json_err(e: serde_json::Error) -> Error {
    Error::Http {
        message: format!("JSON 解析失败: {e}"),
        status: None,
        source: Some(Box::new(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_cache_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "qomicex-modrinth-cache-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn write_cache_entry(dir: &std::path::Path, cache_key: &str, ok: bool, body: &str, age: i64) {
        let tags_dir = dir.join("modrinth");
        std::fs::create_dir_all(&tags_dir).unwrap();
        let payload = serde_json::json!({
            "fetchedAtUnix": now_unix() - age,
            "ok": ok,
            "body": body,
        });
        std::fs::write(
            tags_dir.join(format!("{cache_key}.json")),
            payload.to_string(),
        )
        .unwrap();
    }

    fn base_with_cache(dir: &std::path::Path) -> ModrinthBase {
        ModrinthBase::new(
            reqwest::Client::new(),
            Some("http://127.0.0.1:1/".to_string()),
        )
        .with_cache(Some(dir.to_path_buf()), Duration::from_secs(300))
    }

    #[tokio::test]
    async fn get_loaders_hits_fresh_disk_cache_without_network() {
        let dir = temp_cache_dir("hit");
        write_cache_entry(
            &dir,
            "tags-loader",
            true,
            r#"[{"name":"fabric","icon":null,"description":null,"supported_project_types":["mod","modpack"]}]"#,
            0,
        );

        let loaders = base_with_cache(&dir).get_loaders().await.unwrap();

        assert_eq!(loaders.len(), 1);
        assert_eq!(loaders[0].name, "fabric");
        assert_eq!(loaders[0].supported_project_types, ["mod", "modpack"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_cached_list_is_served_from_cache() {
        let dir = temp_cache_dir("empty");
        write_cache_entry(&dir, "tags-loader", true, "[]", 0);

        let loaders = base_with_cache(&dir).get_loaders().await.unwrap();

        assert!(loaders.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn empty_cached_list_expires_after_retry_window() {
        let dir = temp_cache_dir("empty-stale");
        write_cache_entry(&dir, "tags-loader", true, "[]", 61);

        let err = base_with_cache(&dir).get_loaders().await.unwrap_err();

        assert!(
            matches!(&err, Error::Http { message, .. } if message.starts_with("HTTP 请求失败")),
            "空列表超过 60 秒应回源，实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failed_result_within_window_skips_network() {
        let dir = temp_cache_dir("suppress");
        write_cache_entry(&dir, "tags-loader", false, "", 0);

        let err = base_with_cache(&dir).get_loaders().await.unwrap_err();

        assert!(
            matches!(&err, Error::Http { message, .. } if message.contains("跳过重试")),
            "预期失败抑制错误而非网络错误，实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legacy_bare_array_cache_is_treated_as_miss() {
        let dir = temp_cache_dir("legacy");
        let tags_dir = dir.join("modrinth");
        std::fs::create_dir_all(&tags_dir).unwrap();
        std::fs::write(
            tags_dir.join("tags-loader.json"),
            r#"[{"name":"fabric","supported_project_types":["mod"]}]"#,
        )
        .unwrap();

        let err = base_with_cache(&dir).get_loaders().await.unwrap_err();

        assert!(
            matches!(&err, Error::Http { message, .. } if message.starts_with("HTTP 请求失败")),
            "旧格式缓存应视为未命中回源，实际：{err:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn corrupt_cache_falls_back_to_network_and_records_failure() {
        let dir = temp_cache_dir("corrupt");
        let tags_dir = dir.join("modrinth");
        std::fs::create_dir_all(&tags_dir).unwrap();
        let cache_file = tags_dir.join("tags-loader.json");
        std::fs::write(&cache_file, "{ not json").unwrap();

        let err = base_with_cache(&dir).get_loaders().await.unwrap_err();

        assert!(
            matches!(&err, Error::Http { message, .. } if message.starts_with("HTTP 请求失败")),
            "预期回源后的网络错误，实际：{err:?}"
        );
        let payload: CachedPayload =
            serde_json::from_str(&std::fs::read_to_string(&cache_file).unwrap()).unwrap();
        assert!(!payload.ok);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn modrinth_tag_supported_project_types_round_trips() {
        let tag: ModrinthTag =
            serde_json::from_str(r#"{"name":"forge","icon":null,"description":null}"#).unwrap();
        assert!(tag.supported_project_types.is_empty());

        let tag: ModrinthTag =
            serde_json::from_str(r#"{"name":"datapack","supported_project_types":["datapack"]}"#)
                .unwrap();
        assert_eq!(tag.supported_project_types, ["datapack"]);
        assert_eq!(
            serde_json::to_string(&tag).unwrap(),
            r#"{"name":"datapack","supported_project_types":["datapack"]}"#
        );
    }

    #[test]
    fn v3_category_tags_expose_slug_and_project_type() {
        let raw = r#"[
            {
                "icon": "https://cdn.modrinth.com/data/cached_images/a.png",
                "name": "Adventure",
                "project_type": "mod",
                "header": "https://cdn.modrinth.com/data/cached_images/b.webp",
                "slug": "adventure",
                "description": "Adventure and exploration"
            },
            {
                "icon": "https://cdn.modrinth.com/data/cached_images/c.png",
                "name": "Modded",
                "project_type": "modpack",
                "header": null,
                "slug": "modded",
                "description": "Modpacks"
            }
        ]"#;

        let tags: Vec<ModrinthTag> = serde_json::from_str(raw).unwrap();

        assert_eq!(tags.len(), 2);
        assert_eq!(tags[0].slug.as_deref(), Some("adventure"));
        assert_eq!(tags[0].project_type.as_deref(), Some("mod"));
        assert_eq!(tags[1].slug.as_deref(), Some("modded"));
        assert_eq!(tags[1].project_type.as_deref(), Some("modpack"));
        assert!(tags[0].supported_project_types.is_empty());
    }

    #[test]
    fn v2_loader_tags_have_supported_project_types_and_no_slug() {
        let raw = r#"[{"icon":"https://cdn.modrinth.com/data/cached_images/d.png","name":"bukkit","supported_project_types":["plugin"]}]"#;

        let tags: Vec<ModrinthTag> = serde_json::from_str(raw).unwrap();

        assert_eq!(tags.len(), 1);
        assert_eq!(tags[0].name, "bukkit");
        assert_eq!(tags[0].supported_project_types, ["plugin"]);
        assert_eq!(tags[0].slug, None);
        assert_eq!(tags[0].project_type, None);
    }
}
