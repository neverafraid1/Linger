//! Wire types for the Linlang administrative API.

use serde::{Deserialize, Deserializer};
use serde_json::Value;

pub mod backups;
pub mod clouddrive;
pub mod cover_generator;
pub mod direct_link;
pub mod enhancements;
pub mod external_lists;
pub mod import_emby;
pub mod metadata_issues;
pub mod playback_stats;
pub mod posterizarr;
pub mod scrobble;
pub mod virtual_libraries;
pub mod webhooks_and_metadata;

pub use backups::*;
pub use clouddrive::*;
pub use cover_generator::*;
pub use direct_link::*;
pub use enhancements::*;
pub use external_lists::*;
pub use import_emby::*;
pub use metadata_issues::*;
pub use playback_stats::*;
pub use posterizarr::*;
pub use scrobble::*;
pub use virtual_libraries::*;
pub use webhooks_and_metadata::*;

fn default_true() -> bool {
    true
}

// Keep the same integer-only conversion as resource_ids::deserialize_media_id_str.
fn media_id<E: serde::de::Error>(value: Value) -> Result<String, E> {
    match value {
        Value::String(id) => Ok(id),
        Value::Number(id) if id.is_i64() || id.is_u64() => Ok(id.to_string()),
        _ => Err(E::custom("expected a media ID string or integer")),
    }
}

fn deserialize_opt_media_id_str<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Option::<Value>::deserialize(deserializer)?
        .map(media_id)
        .transpose()
}

fn deserialize_media_id_vec<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<String>, D::Error> {
    match Value::deserialize(deserializer)? {
        Value::Null => Ok(Vec::new()),
        Value::Array(ids) => ids.into_iter().map(media_id).collect(),
        id => Ok(vec![media_id::<D::Error>(id)?]),
    }
}

fn deserialize_opt_media_id_vec<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<String>>, D::Error> {
    // Let Option handle null before the list deserializer converts it to an empty list.
    #[derive(Deserialize)]
    struct MediaIds(#[serde(deserialize_with = "deserialize_media_id_vec")] Vec<String>);

    Ok(Option::<MediaIds>::deserialize(deserializer)?.map(|ids| ids.0))
}

#[cfg(test)]
#[track_caller]
fn assert_wire<T: serde::de::DeserializeOwned + serde::Serialize>(
    expected: Value,
) -> serde_json::Result<()> {
    let dto = serde_json::from_value::<T>(expected.clone())?;
    assert_eq!(serde_json::to_value(dto)?, expected);
    Ok(())
}

// One exporter owns the directory so per-type tests cannot race cleanup or barrel generation.
#[cfg(all(test, feature = "ts-bindings"))]
#[test]
fn export_bindings() -> Result<(), Box<dyn std::error::Error>> {
    use std::{fmt::Write, fs, path::Path};

    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../admin-ui/src/api/generated");
    fs::create_dir_all(&out_dir)?;
    for entry in fs::read_dir(&out_dir)? {
        let path = entry?.path();
        if path.is_file() && path.extension().is_some_and(|ext| ext == "ts") {
            fs::remove_file(path)?;
        }
    }

    // export_all_to includes each root's nested types and enums.
    macro_rules! export {
        ($($dto:ty),+ $(,)?) => {
            $(<$dto as ts_rs::TS>::export_all_to(&out_dir)?;)+
        };
    }
    export!(
        EmbyMigrationPreviewRequest,
        EmbyMigrationPreview,
        EmbyMigrationRequest,
        EmbyImportAccepted,
        EmbyImportJob,
        EmbyImportFailureItem,
        PlaybackStatsSummaryQuery,
        PlaybackStatsSummary,
        PlaybackHistoryQuery,
        PlaybackHistoryPage,
        PlaybackStatsSettings,
        UpdatePlaybackStatsSettingsPayload,
        PlaybackStatsCleanupRequest,
        PlaybackStatsCleanupResult,
        BackupListResponse,
        BackupStatus,
        UploadedBackup,
        ScrobbleStatus,
        ScrobbleDeviceCodeStart,
        ScrobbleDevicePollResult,
        ScrobbleOptionsPayload,
        ScrobbleImportQuery,
        ScrobbleImportReport,
        ScrobbleExportReport,
        ScrobbleLogEntry,
        CloudDriveConfigView,
        UpdateCloudDriveConfigPayload,
        CloudDriveTestResult,
        DirectLinkConfigView,
        UpdateDirectLinkConfigPayload,
        DirectLinkTestRequest,
        DirectLinkTestResult,
        DirectLinkLogEntry,
        DirectLinkCacheClearResult,
        PosterizarrWsStatus,
        PosterizarrConfigView,
        UpdatePosterizarrConfigPayload,
        PosterizarrTestRequest,
        PosterizarrTestResult,
        PosterizarrLogEntry,
        EnhancementsPayload,
        UpdateEnhancementsRequest,
        BackgroundTriggerResponse,
        UserNotificationInfo,
        WebhookTestResult,
        WebhookDeliveryRecord,
        MetadataIssueFilter,
        MetadataScrapeStatus,
        MetadataIssueQuery,
        MetadataIssueItem,
        MetadataIssuePage,
        MetadataRetryRequest,
        MetadataRetryResult,
        MetadataProviderSettings,
        UpdateMetadataProviderSettingsPayload,
        VirtualLibraryConfigDto,
        VirtualOutputModeDto,
        VirtualLibraryDto,
        VirtualLibraryListResponse,
        UpsertVirtualLibraryRequest,
        SmartCollectionSyncResponse,
        VirtualLibraryPreviewRequest,
        VirtualLibraryPreviewItem,
        VirtualLibraryPreviewResponse,
        VirtualLibraryTemplateDto,
        VirtualLibraryTemplatesResponse,
        ExternalListProviderDto,
        ExternalListOutputModeDto,
        ExternalListDto,
        ExternalListListResponse,
        CreateExternalListRequest,
        UpdateExternalListRequest,
        ExternalListSyncResponse,
        ExternalListPresetDto,
        ExternalListPresetsResponse,
        CoverTemplateDto,
        CoverAspectRatioDto,
        CoverSelectionModeDto,
        CoverColorModeDto,
        CoverFontScaleDto,
        CoverImageFormatDto,
        CoverTargetKindDto,
        CoverBatchItemStatusDto,
        CoverFontInfoDto,
        CoverTargetConfigDto,
        CoverTargetSummaryDto,
        CoverGeneratorConfigResponse,
        CoverTargetConfigPatchDto,
        UpdateCoverGeneratorConfigRequest,
        CoverPreviewRequest,
        CoverGenerateRequest,
        CoverGenerateResponse,
        CoverBatchGenerateRequest,
        CoverBatchItemResultDto,
        CoverBatchGenerateResponse,
        CoverFontUploadResponse,
    );

    let mut modules = Vec::new();
    for entry in fs::read_dir(&out_dir)? {
        let path = entry?.path();
        if !path.is_file() || path.extension().is_none_or(|ext| ext != "ts") {
            continue;
        }
        let source = fs::read_to_string(&path)?;
        assert!(!source.contains("bigint"), "bigint in {}", path.display());
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("invalid module name")?;
        if name != "index" {
            modules.push(name.to_owned());
        }
    }
    assert!(!modules.is_empty(), "no admin bindings exported");
    modules.sort_unstable();
    let mut barrel = String::from(
        "// AUTO-GENERATED by cargo test -p emby-dto --features ts-bindings export_bindings. Do not edit manually.\n",
    );
    for name in modules {
        writeln!(barrel, "export * from './{name}'")?;
    }
    fs::write(out_dir.join("index.ts"), barrel)?;
    Ok(())
}
