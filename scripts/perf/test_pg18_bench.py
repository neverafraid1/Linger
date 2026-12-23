"""Unit tests for scripts/perf/pg18_bench.py."""

from __future__ import annotations

import unittest

import pg18_bench


class Pg18BenchTests(unittest.TestCase):
    def test_validate_database_url_rejects_protected_databases(self) -> None:
        for bad in (
            "",
            "   ",
            "postgres://u:p@localhost:5432/linlang",
            "postgres://u:p@localhost:5432/linlang_test",
            "postgres://u:p@localhost:5432/linlang_ci_test",
            "postgres://u:p@localhost:5432/postgres",
            "postgres://u:p@localhost:5432/linger",
            "postgres://u:p@localhost:5432/linger_test",
            "postgres://u:p@localhost:5432/linger_live_test",
            "postgres://u:p@localhost:5432/emby",
            "postgres://u:p@localhost:5432/my_custom_dev_db",
            "postgres://u:p@localhost:5432/linlang%5Fperf%5Fbench",
            "postgres://u:p@localhost:5432/linlang_perf_bench?dbname=linlang",
            "postgres://u:p@localhost:5432/linlang_perf_bench?service=prod",
            "postgres://u:p@localhost:5432/",
            "http://localhost:5432/linlang_perf_bench",
        ):
            with self.subTest(url=bad):
                with self.assertRaises(ValueError):
                    pg18_bench.validate_database_url(bad)

        for ok in (
            "postgres://u:p@localhost:15432/linlang_perf_bench",
            "postgres://u:p@localhost:15432/perf_bench_ab1",
        ):
            self.assertEqual(pg18_bench.validate_database_url(ok), ok)

    def test_render_seed_sql_uses_bigint_schema_and_populates_search_and_people(self) -> None:
        sql = pg18_bench.render_seed_sql(
            movies=100,
            series=10,
            seasons_per_series=2,
            episodes_per_season=5,
            people=50,
            users=5,
        )
        self.assertNotIn("gen_random_uuid() AS entity_id", sql)
        for token in (
            "search_text",
            "pinyin_sort_name",
            "INSERT INTO people",
            "INSERT INTO person_credits",
            "INSERT INTO media_entity_provider_ids",
            "INSERT INTO user_item_data",
            "龍珠",
            "三体",
            "\"Type\":\"Subtitle\"",
            "LinlangEmbyImport",
            "refresh_library_item_counts",
        ):
            self.assertIn(token, sql, f"expected token missing from seed SQL: {token}")

    def test_summarize_timings_computes_percentiles(self) -> None:
        summary = pg18_bench.summarize_timings([1.0, 2.0, 3.0, 4.0, 100.0])
        self.assertEqual(summary["min_ms"], 1.0)
        self.assertEqual(summary["p50_ms"], 3.0)
        self.assertEqual(summary["p95_ms"], 100.0)
        self.assertEqual(summary["max_ms"], 100.0)

    def test_build_psql_cmd_supports_local_and_docker_exec(self) -> None:
        url = "postgres://u:p@127.0.0.1:15432/linlang_perf_bench"
        self.assertEqual(
            pg18_bench.build_psql_cmd(url, None),
            ["psql", "-v", "ON_ERROR_STOP=1", "-X", "-q", url],
        )
        self.assertEqual(
            pg18_bench.build_psql_cmd(url, "linger-eval-db"),
            ["docker", "exec", "-i", "linger-eval-db", "psql", "-v", "ON_ERROR_STOP=1", "-X", "-q", url],
        )

    def test_build_bench_queries_switches_sql_by_schema_capabilities(self) -> None:
        samples = {
            "movie_lib_id": 10,
            "tv_lib_id": 11,
            "movie_version_id": 100,
            "series_version_id": 200,
            "season_version_id": 201,
            "user_id": "00000000-0000-0000-0000-000000000001",
            "person_identity_key": "tmdb:1",
            "emby_server_id": "bench-emby-server",
            "emby_item_id": "movie-10",
        }
        before = dict(pg18_bench.build_bench_queries(False, True, samples))
        after = dict(pg18_bench.build_bench_queries(True, False, samples))

        self.assertIn("media_streams @>", before["has_subtitles_true"])
        self.assertIn("version.has_subtitles = TRUE", after["has_subtitles_true"])

        self.assertIn("linlang_search_bigrams(search_version.path)", before["search_chinese_simplified"])
        self.assertNotIn("search_version.path", after["search_chinese_simplified"])
        self.assertIn("search_entity.search_text <> ''", after["search_traditional_chinese_off"])
        self.assertIn("media_items.genres <> '[]'::jsonb", after["get_similar_items"])
        self.assertIn("media_items.tags <> '[]'::jsonb", after["tags_filter"])
        self.assertIn("next_up_global", after)
        self.assertIn("next_up_series", after)

    def test_compute_write_bench_total_items_matches_sql_ctes(self) -> None:
        # write_sql inserts bench_movies (500) + bench_series (100) + bench_episodes (5000) = 5600
        self.assertEqual(pg18_bench.compute_write_bench_total_items(5000, 500), 5600)


if __name__ == "__main__":
    unittest.main()
