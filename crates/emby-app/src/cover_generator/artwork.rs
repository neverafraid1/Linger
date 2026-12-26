use super::*;

pub(super) async fn read_local_entity_posters(
    state: &AppState,
    entity_ids: &[i64],
    prefer_backdrop: bool,
    limit: usize,
) -> AppResult<Vec<CoverPosterInput>> {
    let paths = emby_db::repo::images::get_entity_artwork_paths(&state.db, entity_ids).await?;
    let mut posters = Vec::with_capacity(limit);
    let mut has_backdrop = false;
    for &entity_id in entity_ids {
        if posters.len() >= limit {
            break;
        }
        // Once we have one widescreen backdrop for HeroBackdrop, prefer 2:3 Primary
        // posters for subsequent entities so floating hero cards get true portrait art.
        let first = prefer_backdrop && !has_backdrop;
        for is_backdrop in [first, !first] {
            if let Some(path) = paths.get(&(entity_id, is_backdrop))
                && let Some(bytes) = read_bounded_local_image(path).await
            {
                has_backdrop |= is_backdrop;
                posters.push(CoverPosterInput { bytes, is_backdrop });
                break;
            }
        }
    }
    Ok(posters)
}

async fn read_bounded_local_image(raw_path: &str) -> Option<Vec<u8>> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty()
        || trimmed
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("http://"))
        || trimmed
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return None;
    }
    let path = Path::new(trimmed);
    let metadata = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        Err(error) => {
            debug!(path = trimmed, %error, "Skipping unavailable cover source image");
            return None;
        }
    };
    if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_POSTER_FILE_BYTES as u64 {
        return None;
    }

    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(error) => {
            debug!(path = trimmed, %error, "Cannot open cover source image");
            return None;
        }
    };
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    let mut limited = file.take(MAX_POSTER_FILE_BYTES as u64 + 1);
    if let Err(error) = limited.read_to_end(&mut bytes).await {
        debug!(path = trimmed, %error, "Cannot read cover source image");
        return None;
    }
    if bytes.is_empty() || bytes.len() > MAX_POSTER_FILE_BYTES {
        return None;
    }
    Some(bytes)
}

pub(super) fn deterministic_shuffle<T>(items: &mut [T], seed: u64) {
    let mut state = if seed == 0 {
        0x243F_6A88_85A3_08D3
    } else {
        seed
    };
    for i in (1..items.len()).rev() {
        state = splitmix64_next(state);
        let j = (state as usize) % (i + 1);
        items.swap(i, j);
    }
}

fn splitmix64_next(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}
