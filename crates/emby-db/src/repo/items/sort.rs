//! Unified Emby `SortBy` / `SortOrder` parser and SQL ordering builder.
//!
//! Emby clients send comma-separated `SortBy` lists (for example
//! `CommunityRating,SortName` or `PremiereDate,ProductionYear,SortName`),
//! case-insensitive key names, and either a single `SortOrder` applied to all
//! keys or a comma-separated per-key `SortOrder` list (`Descending,Ascending`).
//! Parsing into a structured [`SortSpec`] once ensures `query_items`, fast-path
//! eligibility, and non-media list routes never drift apart.

use super::PARENTAL_RATING_VALUE_SQL;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortDirection {
    Ascending,
    Descending,
}

impl SortDirection {
    pub fn parse(raw: &str) -> Self {
        if raw.trim().eq_ignore_ascii_case("Descending") {
            Self::Descending
        } else {
            Self::Ascending
        }
    }

    pub fn parse_first(sort_order: Option<&str>) -> Self {
        sort_order
            .and_then(|raw| raw.split(',').map(str::trim).find(|part| !part.is_empty()))
            .map(Self::parse)
            .unwrap_or(Self::Ascending)
    }

    pub fn sql(self) -> &'static str {
        match self {
            Self::Ascending => "ASC",
            Self::Descending => "DESC",
        }
    }

    pub fn is_descending(self) -> bool {
        matches!(self, Self::Descending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortKey {
    SortName,
    Name,
    DateCreated,
    DateModified,
    DateLastContentAdded,
    PremiereDate,
    ProductionYear,
    CommunityRating,
    CriticRating,
    Runtime,
    OfficialRating,
    IsFolder,
    IndexNumber,
    ParentIndexNumber,
    SeriesPresentation,
    SeriesSortName,
    DatePlayed,
    PlayCount,
    IsPlayed,
    IsFavoriteOrLiked,
    Random,
}

impl SortKey {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "sortname" => Some(Self::SortName),
            "name" => Some(Self::Name),
            "datecreated" => Some(Self::DateCreated),
            "datemodified" => Some(Self::DateModified),
            "datelastcontentadded" | "datelastmediaadded" => Some(Self::DateLastContentAdded),
            "premieredate" => Some(Self::PremiereDate),
            "productionyear" => Some(Self::ProductionYear),
            "communityrating" => Some(Self::CommunityRating),
            "criticrating" => Some(Self::CriticRating),
            "runtime" => Some(Self::Runtime),
            "officialrating" => Some(Self::OfficialRating),
            "isfolder" => Some(Self::IsFolder),
            "indexnumber" => Some(Self::IndexNumber),
            "parentindexnumber" => Some(Self::ParentIndexNumber),
            "seriespresentation" => Some(Self::SeriesPresentation),
            "seriessortname" => Some(Self::SeriesSortName),
            "dateplayed" | "lastplayeddate" => Some(Self::DatePlayed),
            "playcount" => Some(Self::PlayCount),
            "isplayed" => Some(Self::IsPlayed),
            "isfavoriteorliked" | "isfavorite" => Some(Self::IsFavoriteOrLiked),
            "random" => Some(Self::Random),
            _ => None,
        }
    }

    pub fn is_entity_only(self) -> bool {
        !matches!(
            self,
            Self::DateModified
                | Self::Runtime
                | Self::DatePlayed
                | Self::PlayCount
                | Self::IsPlayed
                | Self::IsFavoriteOrLiked
        )
    }

    pub fn needs_user_data(self) -> bool {
        matches!(
            self,
            Self::DatePlayed | Self::PlayCount | Self::IsPlayed | Self::IsFavoriteOrLiked
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SortClause {
    pub key: SortKey,
    pub direction: SortDirection,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortSpec {
    pub clauses: Vec<SortClause>,
    pub primary_direction: SortDirection,
}

impl SortSpec {
    pub fn parse(sort_by: Option<&str>, sort_order: Option<&str>) -> Self {
        let directions: Vec<SortDirection> = sort_order
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .map(SortDirection::parse)
            .collect();
        let primary_direction = directions
            .first()
            .copied()
            .unwrap_or(SortDirection::Ascending);
        let fallback_direction = directions.last().copied().unwrap_or(primary_direction);

        let mut clauses = Vec::new();
        if let Some(raw_sort_by) = sort_by {
            for (index, token) in raw_sort_by
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .enumerate()
            {
                let Some(key) = SortKey::parse(token) else {
                    continue;
                };
                if clauses
                    .iter()
                    .any(|existing: &SortClause| existing.key == key)
                {
                    continue;
                }
                let direction = directions.get(index).copied().unwrap_or(fallback_direction);
                clauses.push(SortClause { key, direction });
            }
        }

        if clauses.is_empty() {
            clauses.push(SortClause {
                key: SortKey::SortName,
                direction: primary_direction,
            });
        } else if clauses.len() == 1 {
            // Preserve Emby's implicit hierarchy tie-breakers when a caller
            // requests a single episode/season ordering key.
            let dir = clauses[0].direction;
            match clauses[0].key {
                SortKey::ParentIndexNumber => {
                    clauses.push(SortClause {
                        key: SortKey::IndexNumber,
                        direction: dir,
                    });
                    clauses.push(SortClause {
                        key: SortKey::SortName,
                        direction: dir,
                    });
                }
                SortKey::IndexNumber => {
                    clauses.push(SortClause {
                        key: SortKey::SortName,
                        direction: dir,
                    });
                }
                _ => {}
            }
        }

        Self {
            clauses,
            primary_direction,
        }
    }

    pub fn primary_key(&self) -> SortKey {
        self.clauses
            .first()
            .map(|clause| clause.key)
            .unwrap_or(SortKey::SortName)
    }

    pub fn is_primary_date_created(&self) -> bool {
        self.primary_key() == SortKey::DateCreated
    }

    pub fn is_entity_only(&self) -> bool {
        self.clauses
            .iter()
            .all(|clause| clause.key.is_entity_only())
    }

    pub fn has_random(&self) -> bool {
        self.clauses
            .iter()
            .any(|clause| clause.key == SortKey::Random)
    }

    pub fn needs_user_data(&self) -> bool {
        self.clauses
            .iter()
            .any(|clause| clause.key.needs_user_data())
    }

    /// Expands this spec into concrete SQL sort terms for `query_items`.
    pub(super) fn sql_terms(
        &self,
        entity_fast_path: bool,
        has_user_data_join: bool,
        use_pinyin_sort: bool,
    ) -> Vec<SqlSortTerm> {
        let series_version_id_expr = if entity_fast_path {
            "media_items.primary_version_id"
        } else {
            "version.id"
        };
        let sort_name_expr = if use_pinyin_sort {
            "COALESCE(NULLIF(media_items.pinyin_sort_name, ''), LOWER(COALESCE(NULLIF(BTRIM(media_items.sort_name), ''), media_items.name)))"
        } else {
            "media_items.sort_name"
        };
        let mut terms = Vec::with_capacity(self.clauses.len());
        for clause in &self.clauses {
            match clause.key {
                SortKey::SortName => {
                    if use_pinyin_sort {
                        terms.push(SqlSortTerm::computed(sort_name_expr, clause.direction));
                    } else {
                        terms.push(SqlSortTerm::column("media_items.sort_name", clause.direction));
                    }
                }
                SortKey::Name => {
                    terms.push(SqlSortTerm::not_null_column("media_items.name", clause.direction))
                }
                SortKey::DateCreated => terms.push(SqlSortTerm::not_null_column(
                    "media_items.date_created",
                    clause.direction,
                )),
                SortKey::DateModified => terms.push(SqlSortTerm::computed(
                    "GREATEST(media_items.date_modified, version.date_modified)",
                    clause.direction,
                )),
                SortKey::DateLastContentAdded => {
                    let expr = format!(
                        "CASE \
                            WHEN media_items.type = 'Series' THEN COALESCE(\
                                (SELECT ep.date_created FROM media_entities ep \
                                 WHERE ep.series_id = {series_version_id_expr} AND ep.type = 'Episode' \
                                 ORDER BY ep.date_created DESC LIMIT 1), \
                                media_items.date_created) \
                            WHEN media_items.type = 'Season' THEN COALESCE(\
                                (SELECT ep.date_created FROM media_entities ep \
                                 WHERE ep.season_id = {series_version_id_expr} AND ep.type = 'Episode' \
                                 ORDER BY ep.date_created DESC LIMIT 1), \
                                media_items.date_created) \
                            ELSE media_items.date_created \
                         END"
                    );
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::PremiereDate => terms.push(SqlSortTerm::column(
                    "media_items.premiere_date",
                    clause.direction,
                )),
                SortKey::ProductionYear => terms.push(SqlSortTerm::column(
                    "media_items.production_year",
                    clause.direction,
                )),
                SortKey::CommunityRating => terms.push(SqlSortTerm::column(
                    "media_items.community_rating",
                    clause.direction,
                )),
                SortKey::CriticRating => terms.push(SqlSortTerm::computed(
                    "CASE WHEN NULLIF(BTRIM(media_items.extra_data->>'CriticRating'), '') ~ '^-?[0-9]+(\\.[0-9]+)?$' \
                     THEN (media_items.extra_data->>'CriticRating')::DOUBLE PRECISION ELSE NULL END",
                    clause.direction,
                )),
                SortKey::Runtime => terms.push(SqlSortTerm::column(
                    "version.run_time_ticks",
                    clause.direction,
                )),
                SortKey::OfficialRating => {
                    let expr = format!(
                        "CASE WHEN NULLIF(BTRIM(media_items.official_rating), '') IS NULL \
                         THEN NULL ELSE ({PARENTAL_RATING_VALUE_SQL}) END"
                    );
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::IsFolder => terms.push(SqlSortTerm::not_null_column(
                    "media_items.is_folder",
                    clause.direction,
                )),
                SortKey::IndexNumber => terms.push(SqlSortTerm::column(
                    "media_items.index_number",
                    clause.direction,
                )),
                SortKey::ParentIndexNumber => terms.push(SqlSortTerm::column(
                    "media_items.parent_index_number",
                    clause.direction,
                )),
                SortKey::SeriesPresentation => {
                    terms.push(SqlSortTerm::computed(
                        "COALESCE(media_items.parent_index_number, media_items.index_number)",
                        clause.direction,
                    ));
                    terms.push(SqlSortTerm::computed(
                        "CASE WHEN media_items.type = 'Season' THEN 0 WHEN media_items.type = 'Episode' THEN 1 ELSE 2 END",
                        SortDirection::Ascending,
                    ));
                    terms.push(SqlSortTerm::column(
                        "media_items.index_number",
                        clause.direction,
                    ));
                    terms.push(SqlSortTerm::column(
                        "media_items.sort_name",
                        clause.direction,
                    ));
                }
                SortKey::SeriesSortName => {
                    let expr = if use_pinyin_sort {
                        "COALESCE((SELECT COALESCE(NULLIF(se.pinyin_sort_name, ''), LOWER(COALESCE(NULLIF(BTRIM(se.sort_name), ''), se.name))) \
                                   FROM media_versions sv \
                                   JOIN media_entities se ON se.id = sv.entity_id \
                                   WHERE sv.id = media_items.series_id), \
                                  COALESCE(NULLIF(media_items.pinyin_sort_name, ''), LOWER(COALESCE(NULLIF(BTRIM(media_items.sort_name), ''), media_items.name))))"
                    } else {
                        "COALESCE((SELECT se.sort_name FROM media_versions sv \
                                   JOIN media_entities se ON se.id = sv.entity_id \
                                   WHERE sv.id = media_items.series_id), media_items.sort_name)"
                    };
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::DatePlayed => {
                    let expr = if has_user_data_join {
                        "sort_user_data.last_played_date"
                    } else {
                        "NULL::TIMESTAMPTZ"
                    };
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::PlayCount => {
                    let expr = if has_user_data_join {
                        "COALESCE(sort_user_data.play_count, 0)"
                    } else {
                        "0"
                    };
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::IsPlayed => {
                    // Emby sorts played items first on Ascending and unplayed first on Descending.
                    let expr = if has_user_data_join {
                        "CASE WHEN COALESCE(sort_user_data.played, FALSE) THEN 0 ELSE 1 END"
                    } else {
                        "1"
                    };
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::IsFavoriteOrLiked => {
                    let expr = if has_user_data_join {
                        "COALESCE(sort_user_data.is_favorite, FALSE)"
                    } else {
                        "FALSE"
                    };
                    terms.push(SqlSortTerm::computed(expr, clause.direction));
                }
                SortKey::Random => terms.push(SqlSortTerm::random()),
            }
        }
        terms
    }
}

#[derive(Debug, Clone)]
pub(super) struct SqlSortTerm {
    pub expr: String,
    pub direction: SortDirection,
    /// Plain table columns can be repeated directly in `ORDER BY` inside the
    /// `page` CTE so PostgreSQL can match existing B-tree indexes. Computed
    /// expressions / subqueries are referenced by their `_sort_N` projection
    /// alias to avoid evaluating them twice.
    pub is_plain_column: bool,
    pub is_random: bool,
    /// `NOT NULL` schema columns (`date_created`, `name`, `is_folder`) omit
    /// `NULLS LAST` so PostgreSQL's B-tree pathkey matcher can satisfy both
    /// forward `DESC` and backward `ASC` index scans without `Sort` nodes.
    pub nullable: bool,
}

impl SqlSortTerm {
    pub(super) fn column(expr: impl Into<String>, direction: SortDirection) -> Self {
        Self {
            expr: expr.into(),
            direction,
            is_plain_column: true,
            is_random: false,
            nullable: true,
        }
    }

    pub(super) fn not_null_column(expr: impl Into<String>, direction: SortDirection) -> Self {
        Self {
            expr: expr.into(),
            direction,
            is_plain_column: true,
            is_random: false,
            nullable: false,
        }
    }

    fn computed(expr: impl Into<String>, direction: SortDirection) -> Self {
        Self {
            expr: expr.into(),
            direction,
            is_plain_column: false,
            is_random: false,
            nullable: true,
        }
    }

    fn random() -> Self {
        Self {
            expr: "RANDOM()".into(),
            direction: SortDirection::Ascending,
            is_plain_column: false,
            is_random: true,
            nullable: false,
        }
    }

    pub fn alias(index: usize) -> String {
        format!("_sort_{index}")
    }

    pub(super) fn order_by_expr(&self, expr: &str) -> String {
        if self.is_random {
            format!("{expr} ASC")
        } else if self.nullable {
            format!("{expr} {} NULLS LAST", self.direction.sql())
        } else {
            format!("{expr} {}", self.direction.sql())
        }
    }
}

pub(super) fn projected_sort_order_parts(
    sql_terms: &[SqlSortTerm],
    prefix: &str,
    stable_id_col: &str,
    primary_dir: &str,
) -> Vec<String> {
    let mut parts = Vec::with_capacity(sql_terms.len() + 1);
    for (index, term) in sql_terms.iter().enumerate() {
        let alias = SqlSortTerm::alias(index);
        parts.push(term.order_by_expr(&format!("{prefix}{alias}")));
    }
    parts.push(format!("{prefix}{stable_id_col} {primary_dir}"));
    parts
}

#[cfg(test)]
mod tests {
    use super::{SortClause, SortDirection, SortKey, SortSpec};

    #[test]
    fn parses_multi_key_and_case_insensitive_sort_specs() {
        let spec = SortSpec::parse(Some("communityrating, sortname"), Some("descending"));
        assert_eq!(
            spec.clauses,
            vec![
                SortClause {
                    key: SortKey::CommunityRating,
                    direction: SortDirection::Descending,
                },
                SortClause {
                    key: SortKey::SortName,
                    direction: SortDirection::Descending,
                },
            ]
        );
        assert!(spec.is_entity_only());
        assert!(!spec.has_random());
        assert!(!spec.needs_user_data());
    }

    #[test]
    fn pairs_per_key_sort_orders_and_repeats_last_direction() {
        let spec = SortSpec::parse(
            Some("PremiereDate,ProductionYear,SortName"),
            Some("Descending,Ascending"),
        );
        assert_eq!(
            spec.clauses,
            vec![
                SortClause {
                    key: SortKey::PremiereDate,
                    direction: SortDirection::Descending,
                },
                SortClause {
                    key: SortKey::ProductionYear,
                    direction: SortDirection::Ascending,
                },
                SortClause {
                    key: SortKey::SortName,
                    direction: SortDirection::Ascending,
                },
            ]
        );
    }

    #[test]
    fn expands_single_hierarchy_keys_and_guards_fast_path_requirements() {
        let ep = SortSpec::parse(Some("ParentIndexNumber"), Some("Ascending"));
        assert_eq!(
            ep.clauses.iter().map(|c| c.key).collect::<Vec<_>>(),
            vec![
                SortKey::ParentIndexNumber,
                SortKey::IndexNumber,
                SortKey::SortName,
            ]
        );

        let rt = SortSpec::parse(Some("Runtime,SortName"), Some("Descending"));
        assert!(!rt.is_entity_only());
        assert!(!rt.needs_user_data());

        let dp = SortSpec::parse(Some("DatePlayed,SortName"), Some("Descending"));
        assert!(!dp.is_entity_only());
        assert!(dp.needs_user_data());

        let rnd = SortSpec::parse(Some("Random,SortName"), None);
        assert!(rnd.has_random());
        assert!(rnd.is_entity_only());

        let dlca = SortSpec::parse(Some("DateLastContentAdded,SortName"), Some("Descending"));
        assert!(dlca.is_entity_only());
    }
}
