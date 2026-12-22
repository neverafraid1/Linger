use super::*;

#[derive(Clone)]
pub(super) struct SourceEmby {
    pub(super) client: Client,
    pub(super) base_url: Url,
    pub(super) api_key: String,
    pub(super) image_semaphore: Arc<Semaphore>,
}

pub(super) static SOURCE_EMBY_HTTP_CLIENT: LazyLock<Result<Client, String>> = LazyLock::new(|| {
    Client::builder()
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(90))
        // Never forward the source API key through an arbitrary redirect.
        // Administrators should enter the final Emby base URL explicitly.
        .redirect(reqwest::redirect::Policy::none())
        .user_agent("Linlang Emby Migration")
        .build()
        .map_err(|error| error.to_string())
});

pub(super) static SOURCE_IMAGE_SEMAPHORE: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(IMPORT_IMAGE_CONCURRENCY)));

impl SourceEmby {
    pub(super) fn new(server_url: &str, api_key: &str) -> AppResult<Self> {
        let api_key = api_key.trim();
        if api_key.is_empty() {
            return Err(AppError::ValidationError("ApiKey is required".into()));
        }
        let mut base_url = Url::parse(server_url.trim())
            .map_err(|_| AppError::ValidationError("ServerUrl is not a valid URL".into()))?;
        if !matches!(base_url.scheme(), "http" | "https") {
            return Err(AppError::ValidationError(
                "ServerUrl must use http or https".into(),
            ));
        }
        if !base_url.username().is_empty() || base_url.password().is_some() {
            return Err(AppError::ValidationError(
                "ServerUrl must not contain credentials".into(),
            ));
        }
        if base_url.host_str().is_none()
            || base_url.query().is_some()
            || base_url.fragment().is_some()
        {
            return Err(AppError::ValidationError(
                "ServerUrl must be a server base URL without query or fragment".into(),
            ));
        }
        let path = format!("{}/", base_url.path().trim_end_matches('/'));
        base_url.set_path(&path);
        let client = SOURCE_EMBY_HTTP_CLIENT
            .as_ref()
            .map(Clone::clone)
            .map_err(|error| {
                AppError::InternalError(format!("Cannot create Emby client: {error}"))
            })?;
        Ok(Self {
            client,
            base_url,
            api_key: api_key.to_owned(),
            image_semaphore: Arc::clone(&SOURCE_IMAGE_SEMAPHORE),
        })
    }

    pub(super) fn endpoint(&self, segments: &[&str]) -> AppResult<Url> {
        let mut url = self.base_url.clone();
        {
            let mut path = url.path_segments_mut().map_err(|_| {
                AppError::ValidationError("ServerUrl cannot be used as a base URL".into())
            })?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    pub(super) async fn get_json(&self, url: Url, operation: &str) -> AppResult<Value> {
        let response = self
            .client
            .get(url)
            .header("X-Emby-Token", &self.api_key)
            .header(header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| {
                AppError::InternalError(format!("Source Emby {operation} failed: {error}"))
            })?;
        if !response.status().is_success() {
            return Err(AppError::InternalError(format!(
                "Source Emby {operation} returned HTTP {}",
                response.status()
            )));
        }
        response.json::<Value>().await.map_err(|error| {
            AppError::InternalError(format!(
                "Source Emby {operation} returned invalid JSON: {error}"
            ))
        })
    }

    pub(super) async fn preview(&self) -> AppResult<MigrationPreview> {
        let system = self
            .get_json(self.endpoint(&["System", "Info"])?, "system info")
            .await?;
        let folders = self
            .get_json(
                self.endpoint(&["Library", "VirtualFolders"])?,
                "library listing",
            )
            .await?;
        let mut users_url = self.endpoint(&["Users", "Query"])?;
        users_url
            .query_pairs_mut()
            .append_pair("StartIndex", "0")
            .append_pair("Limit", "10000");
        let users_value = match self.get_json(users_url, "user listing").await {
            Ok(value) => value,
            Err(_) => {
                self.get_json(self.endpoint(&["Users"])?, "user listing")
                    .await?
            }
        };

        let libraries = value_items(&folders)
            .iter()
            .filter_map(source_library)
            .collect();
        let users = value_items(&users_value)
            .iter()
            .filter_map(source_user)
            .collect();
        Ok(MigrationPreview {
            server_name: string_field(&system, "ServerName")
                .or_else(|| string_field(&system, "Name"))
                .unwrap_or_else(|| "Emby".into()),
            server_version: string_field(&system, "Version").unwrap_or_default(),
            server_id: string_field(&system, "Id")
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| stable_identity(self.base_url.as_str())),
            libraries,
            users,
        })
    }

    pub(super) async fn preview_with_images(&self) -> AppResult<MigrationPreview> {
        let mut preview = self.preview().await?;
        let thumbnail_jobs = preview
            .libraries
            .iter()
            .enumerate()
            .filter(|(_, library)| library.primary_image_tag.is_some())
            .map(|(index, library)| {
                (
                    index,
                    library
                        .primary_image_item_id
                        .clone()
                        .unwrap_or_else(|| library.item_id.clone()),
                )
            })
            .collect::<Vec<_>>();
        let thumbnails = futures_util::stream::iter(
            thumbnail_jobs
                .into_iter()
                .map(|(index, item_id)| {
                    let source = self.clone();
                    async move {
                        let image = source
                            .image_resized(
                                "Items",
                                &item_id,
                                "Primary",
                                0,
                                Some(PREVIEW_IMAGE_SIZE),
                            )
                            .await;
                        let data_url = match image {
                            Ok(Some(image)) => preview_image_data_url(image),
                            Ok(None) => None,
                            Err(error) => {
                                tracing::debug!(%error, source_item_id = %item_id, "Cannot load Emby library preview image");
                                None
                            }
                        };
                        (index, data_url)
                    }
                }),
        )
        .buffer_unordered(IMPORT_IMAGE_CONCURRENCY)
        .collect::<Vec<_>>()
        .await;
        for (index, data_url) in thumbnails {
            preview.libraries[index].primary_image_data_url = data_url;
        }
        Ok(preview)
    }

    pub(super) async fn item_page(
        &self,
        parent_id: &str,
        include_types: &str,
        start_index: usize,
    ) -> AppResult<SourcePage> {
        let mut url = self.endpoint(&["Items"])?;
        url.query_pairs_mut()
            .append_pair("ParentId", parent_id)
            .append_pair("Recursive", "true")
            .append_pair("IncludeItemTypes", include_types)
            // Emby may group multiple physical versions at the query layer.
            // Import each version so Linlang can rebuild the same canonical
            // work with independently addressable media sources.
            .append_pair("GroupItems", "false")
            .append_pair("EnableTotalRecordCount", "true")
            .append_pair("Fields", SOURCE_ITEM_FIELDS)
            .append_pair("StartIndex", &start_index.to_string())
            .append_pair("Limit", &SOURCE_PAGE_SIZE.to_string())
            .append_pair(
                "EnableImageTypes",
                "Primary,Backdrop,Thumb,Logo,Banner,Art,Disc",
            );
        let value = self.get_json(url, "item listing").await?;
        Ok(SourcePage {
            total: usize_field(&value, "TotalRecordCount")
                .unwrap_or_else(|| value_items(&value).len()),
            items: value_items(&value).to_vec(),
        })
    }

    pub(super) async fn collection_page(
        &self,
        parent_id: &str,
        start_index: usize,
    ) -> AppResult<SourcePage> {
        let mut url = self.endpoint(&["Items"])?;
        url.query_pairs_mut()
            .append_pair("ParentId", parent_id)
            .append_pair("Recursive", "true")
            .append_pair("IncludeItemTypes", "BoxSet")
            .append_pair("EnableTotalRecordCount", "true")
            .append_pair("Fields", SOURCE_COLLECTION_FIELDS)
            .append_pair("StartIndex", &start_index.to_string())
            .append_pair("Limit", &SOURCE_PAGE_SIZE.to_string())
            .append_pair(
                "EnableImageTypes",
                "Primary,Backdrop,Thumb,Logo,Banner,Art,Disc",
            );
        let value = self.get_json(url, "collection listing").await?;
        Ok(SourcePage {
            total: usize_field(&value, "TotalRecordCount")
                .unwrap_or_else(|| value_items(&value).len()),
            items: value_items(&value).to_vec(),
        })
    }

    pub(super) async fn collection_members(&self, collection_id: &str) -> AppResult<Vec<Value>> {
        let mut items = Vec::new();
        loop {
            let mut url = self.endpoint(&["Items"])?;
            url.query_pairs_mut()
                .append_pair("ParentId", collection_id)
                .append_pair("Recursive", "false")
                .append_pair("IncludeItemTypes", "Movie")
                .append_pair("GroupItems", "false")
                .append_pair("EnableTotalRecordCount", "true")
                .append_pair("Fields", SOURCE_COLLECTION_MEMBER_FIELDS)
                .append_pair("StartIndex", &items.len().to_string())
                .append_pair("Limit", &SOURCE_PAGE_SIZE.to_string())
                .append_pair("EnableImages", "false");
            let value = self.get_json(url, "collection members").await?;
            let total = usize_field(&value, "TotalRecordCount")
                .unwrap_or_else(|| value_items(&value).len());
            let page = value_items(&value);
            if page.is_empty() {
                break;
            }
            items.extend_from_slice(page);
            if items.len() >= total {
                break;
            }
        }
        Ok(items)
    }

    pub(super) async fn people_by_ids(&self, ids: &[String]) -> AppResult<Vec<Value>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut url = self.endpoint(&["Items"])?;
        url.query_pairs_mut()
            .append_pair("Ids", &ids.join(","))
            .append_pair("Fields", SOURCE_PERSON_FIELDS)
            .append_pair("Limit", &ids.len().to_string())
            .append_pair("EnableImageTypes", "Primary");
        let value = self.get_json(url, "person metadata").await?;
        Ok(value_items(&value).to_vec())
    }

    pub(super) async fn image(
        &self,
        prefix: &str,
        item_id: &str,
        image_type: &str,
        index: i32,
    ) -> AppResult<Option<DownloadedImage>> {
        self.image_resized(prefix, item_id, image_type, index, None)
            .await
    }

    pub(super) async fn image_resized(
        &self,
        prefix: &str,
        item_id: &str,
        image_type: &str,
        index: i32,
        max_size: Option<u32>,
    ) -> AppResult<Option<DownloadedImage>> {
        let _permit =
            self.image_semaphore.acquire().await.map_err(|_| {
                AppError::InternalError("Source Emby image semaphore closed".into())
            })?;
        let index_text = index.to_string();
        let indexed_image = image_type.eq_ignore_ascii_case("Backdrop")
            || image_type.eq_ignore_ascii_case("Chapter");
        let segments = if index == 0 && !indexed_image {
            vec![prefix, item_id, "Images", image_type]
        } else {
            vec![prefix, item_id, "Images", image_type, &index_text]
        };
        let mut url = self.endpoint(&segments)?;
        if let Some(max_size) = max_size {
            url.query_pairs_mut()
                .append_pair("maxWidth", &max_size.to_string())
                .append_pair("maxHeight", &max_size.to_string())
                .append_pair("quality", "85");
        }
        let mut request = self.client.get(url).header("X-Emby-Token", &self.api_key);
        if max_size.is_some() {
            request = request.timeout(Duration::from_secs(15));
        }
        let response = request.send().await.map_err(|error| {
            AppError::InternalError(format!("Source Emby image download failed: {error}"))
        })?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !response.status().is_success() {
            return Err(AppError::InternalError(format!(
                "Source Emby image download returned HTTP {}",
                response.status()
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_SOURCE_IMAGE_BYTES as u64)
        {
            return Err(AppError::ValidationError(
                "Source image exceeds the 64 MiB limit".into(),
            ));
        }
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| {
                AppError::InternalError(format!("Source Emby image read failed: {error}"))
            })?;
            if bytes
                .len()
                .checked_add(chunk.len())
                .is_none_or(|size| size > MAX_SOURCE_IMAGE_BYTES)
            {
                return Err(AppError::ValidationError(
                    "Source image exceeds the 64 MiB limit".into(),
                ));
            }
            bytes.extend_from_slice(&chunk);
        }
        // Some stale Emby image records return HTTP 200 with an empty body.
        // Treat that exactly like a missing optional image instead of storing
        // the SHA-256 tag of an invalid zero-byte blob.
        if bytes.is_empty() {
            return Ok(None);
        }
        Ok(Some(DownloadedImage {
            bytes,
            content_type,
        }))
    }
}

pub(super) struct SourcePage {
    pub(super) items: Vec<Value>,
    pub(super) total: usize,
}

pub(super) struct DownloadedImage {
    pub(super) bytes: Vec<u8>,
    pub(super) content_type: Option<String>,
}

#[derive(Default)]
pub(super) struct PersonImportCache {
    pub(super) identities: HashMap<String, String>,
    pub(super) public_ids: HashMap<String, i64>,
    pub(super) completed: HashSet<String>,
}

#[derive(Default)]
pub(super) struct MigrationImportCache {
    pub(super) imported_images: Arc<ImportedImageCache>,
    pub(super) people: PersonImportCache,
    pub(super) source_item_targets: HashMap<String, Uuid>,
}

pub(super) type ImportedImageKey = (String, Uuid, String, i32);

#[derive(Default)]
pub(super) struct ImportedImageCache {
    pub(super) completed: Mutex<HashSet<ImportedImageKey>>,
    locks: Mutex<HashMap<ImportedImageKey, Weak<Mutex<()>>>>,
}

impl ImportedImageCache {
    pub(super) async fn lock_for(&self, key: ImportedImageKey) -> Arc<Mutex<()>> {
        let mut locks = self.locks.lock().await;
        if let Some(existing) = locks.get(&key).and_then(Weak::upgrade) {
            return existing;
        }
        if locks.len() >= 1024 {
            locks.retain(|_, lock| lock.strong_count() > 0);
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }
}

#[derive(Default)]
pub(super) struct LibraryImportContext {
    pub(super) source_series_targets: HashMap<String, Uuid>,
    pub(super) source_season_targets: HashMap<String, Uuid>,
    pub(super) source_series_season_targets: HashMap<(String, Option<i32>), Uuid>,
}
