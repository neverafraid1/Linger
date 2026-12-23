"""Unit tests for scripts/audit-pg-indexes.py."""

from __future__ import annotations

import importlib.util
import pathlib
import sys
import tempfile
import unittest

SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
AUDIT_SCRIPT = SCRIPTS_DIR / "audit-pg-indexes.py"
REPO_ROOT = SCRIPTS_DIR.parent


def load_audit_module():
    if not AUDIT_SCRIPT.exists():
        raise ModuleNotFoundError(f"Missing module file: {AUDIT_SCRIPT}")
    spec = importlib.util.spec_from_file_location("audit_pg_indexes", AUDIT_SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


class AuditPgIndexesTests(unittest.TestCase):
    def test_verify_anchors_detects_missing_anchor(self) -> None:
        mod = load_audit_module()
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            src = root / "sample.rs"
            src.write_text("SELECT * FROM media_entities WHERE type = 'Movie';\n", encoding="utf-8")
            ok_entry = mod.CorpusEntry(
                name="ok_case",
                source_file="sample.rs",
                sql_anchor="FROM media_entities WHERE type = 'Movie'",
                sql="SELECT 1",
            )
            bad_entry = mod.CorpusEntry(
                name="stale_case",
                source_file="sample.rs",
                sql_anchor="NON_EXISTENT_ANCHOR",
                sql="SELECT 1",
            )
            self.assertEqual(mod.verify_anchors(root, [ok_entry]), [])
            errors = mod.verify_anchors(root, [ok_entry, bad_entry])
            self.assertEqual(len(errors), 1)
            self.assertIn("stale_case", errors[0])
            self.assertIn("sample.rs", errors[0])

    def test_extract_plan_scans_walks_nested_nodes(self) -> None:
        mod = load_audit_module()
        plan = {
            "Plan": {
                "Node Type": "Nested Loop",
                "Total Cost": 42.5,
                "Plans": [
                    {
                        "Node Type": "Bitmap Heap Scan",
                        "Relation Name": "media_entities",
                        "Plans": [
                            {
                                "Node Type": "Bitmap Index Scan",
                                "Index Name": "media_entities_chinese_search_bigram_idx",
                            }
                        ],
                    },
                    {
                        "Node Type": "Index Only Scan",
                        "Index Name": "media_versions_pkey",
                        "Plans": [
                            {
                                "Node Type": "Seq Scan",
                                "Relation Name": "library_item_counts",
                            }
                        ],
                    },
                ],
            }
        }
        scans = mod.extract_plan_scans(plan)
        self.assertEqual(
            scans["indexes"],
            ["media_entities_chinese_search_bigram_idx", "media_versions_pkey"],
        )
        self.assertEqual(scans["seq_scans"], ["library_item_counts"])
        self.assertEqual(scans["total_cost"], 42.5)

    def test_find_left_prefix_duplicates_matches_compatible_btrees_only(self) -> None:
        mod = load_audit_module()
        indexes = [
            mod.IndexMeta(
                table="media_entities",
                name="media_entities_parent_idx",
                access_method="btree",
                is_unique=False,
                columns=("parent_id",),
                predicate=None,
                indexdef="CREATE INDEX media_entities_parent_idx ON public.media_entities USING btree (parent_id)",
            ),
            mod.IndexMeta(
                table="media_entities",
                name="media_entities_parent_sort_name_idx",
                access_method="btree",
                is_unique=False,
                columns=("parent_id", "sort_name", "id"),
                predicate="(parent_id IS NOT NULL)",
                indexdef="CREATE INDEX media_entities_parent_sort_name_idx ON public.media_entities USING btree (parent_id, sort_name, id) WHERE (parent_id IS NOT NULL)",
            ),
            mod.IndexMeta(
                table="media_entities",
                name="media_entities_season_idx",
                access_method="btree",
                is_unique=False,
                columns=("season_id",),
                predicate=None,
                indexdef="CREATE INDEX media_entities_season_idx ON public.media_entities USING btree (season_id)",
            ),
            mod.IndexMeta(
                table="media_entities",
                name="media_entities_episode_season_created_idx",
                access_method="btree",
                is_unique=False,
                columns=("season_id", "date_created DESC"),
                predicate="((type = 'Episode'::text) AND (season_id IS NOT NULL))",
                indexdef="CREATE INDEX media_entities_episode_season_created_idx ON public.media_entities USING btree (season_id, date_created DESC) WHERE ((type = 'Episode'::text) AND (season_id IS NOT NULL))",
            ),
        ]
        dups = mod.find_left_prefix_duplicates(indexes)
        self.assertIn(("media_entities_parent_idx", "media_entities_parent_sort_name_idx"), dups)
        self.assertNotIn(
            ("media_entities_season_idx", "media_entities_episode_season_created_idx"),
            dups,
        )

    def test_diff_simulation_flags_new_seq_scan_and_cost_regression(self) -> None:
        mod = load_audit_module()
        baseline = {
            "q_ok": {"indexes": ["idx_a"], "seq_scans": [], "total_cost": 10.0},
            "q_seq": {"indexes": ["idx_b"], "seq_scans": [], "total_cost": 10.0},
            "q_cost": {"indexes": ["idx_c"], "seq_scans": [], "total_cost": 10.0},
            "q_low_cost": {"indexes": ["idx_d"], "seq_scans": [], "total_cost": 4.0},
        }
        simulated = {
            "q_ok": {"indexes": ["idx_alt"], "seq_scans": [], "total_cost": 12.0},
            "q_seq": {"indexes": [], "seq_scans": ["media_entities"], "total_cost": 5000.0},
            "q_cost": {"indexes": ["idx_alt2"], "seq_scans": [], "total_cost": 35.0},
            "q_low_cost": {"indexes": ["idx_alt3"], "seq_scans": [], "total_cost": 12.0},
        }
        diffs = {d["name"]: d for d in mod.diff_simulation(baseline, simulated)}
        self.assertEqual(diffs["q_ok"]["status"], "OK")
        self.assertEqual(diffs["q_seq"]["status"], "REGRESSION")
        self.assertEqual(diffs["q_cost"]["status"], "COST_REGRESSION")
        self.assertEqual(diffs["q_low_cost"]["status"], "COST_REGRESSION")

    def test_builtin_corpus_anchors_exist_in_repo(self) -> None:
        mod = load_audit_module()
        self.assertEqual(mod.verify_anchors(REPO_ROOT, mod.CORPUS), [])

    def test_simulate_drop_rejects_protected_databases(self) -> None:
        mod = load_audit_module()
        for protected in ("linlang", "linlang_test", "linlang_ci_test", "linger", "postgres", "emby", "custom_db"):
            with self.subTest(db=protected):
                with self.assertRaises(ValueError):
                    mod.main(
                        [
                            "--database-url",
                            f"postgres://u:p@127.0.0.1:15432/{protected}",
                            "--simulate-drop",
                            "media_entities_studios_idx",
                        ]
                    )


if __name__ == "__main__":
    unittest.main()
