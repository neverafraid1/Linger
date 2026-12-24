"""Offline regression tests for the Emby comparison setup."""

import io
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest.mock import Mock, patch
from urllib.parse import parse_qs, urlsplit

import emby_compare as compare


class CompareGuardTests(unittest.TestCase):
    def setUp(self):
        self.media = Path("/fixtures/compare")
        self.folder = {
            "Name": "Fixture", "Id": "17", "CollectionType": "movies", "Locations": ["/real"]
        }
        self.enterContext(
            patch.multiple(
                compare,
                LOCAL_URL="http://local:8096",
                REFERENCE_URL="http://reference:8096",
                REFERENCE_API_KEY="key",
                LOCAL_LIBRARY_NAME="Fixture",
                LOCAL_ADMIN_PASSWORD="admin123",
                DATABASE_URL="postgres://db/linlang_test",
            )
        )
        self.http = self.enterContext(patch("requests.sessions.Session.request"))
        self.query = self.enterContext(patch.object(compare, "get_json"))
        self.query.return_value = {"Items": [self.folder]}
        self.delete = self.enterContext(patch("requests.delete"))
        self.create = self.enterContext(patch.object(compare, "post_json"))

    def test_same_origin_rejected_before_setup_or_http(self):
        with patch.object(compare, "run_comparison") as setup:
            for local, reference in [
                ("http://host:8096", "http://host:8096"),
                ("HTTPS://Host/emby/", "https://host:443/other"),
                ("http://host.:80", "http://HOST"),
                ("http://[::1]", "http://[0:0:0:0:0:0:0:1]:80"),
            ]:
                with self.subTest(local=local), redirect_stderr(io.StringIO()) as err:
                    with self.assertRaises(SystemExit) as failure:
                        compare.main(["--local-url", local, "--reference-url", reference])
                    self.assertEqual(failure.exception.code, 2)
                    self.assertIn("distinct origins", err.getvalue())
            setup.assert_not_called()
        self.http.assert_not_called()
        self.query.assert_not_called()
        self.delete.assert_not_called()
        self.create.assert_not_called()

    def test_destructive_setup_is_opt_in(self):
        with patch.object(compare, "run_comparison") as setup:
            compare.main([])
            setup.assert_called_once_with(allow_destructive_setup=False)
            compare.main(["--allow-destructive-setup"])
            setup.assert_called_with(allow_destructive_setup=True)

    def test_opt_in_cannot_bypass_same_origin_from_environment(self):
        with patch.object(compare, "REFERENCE_URL", "http://LOCAL:8096/emby"):
            with redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit):
                compare.main(["--allow-destructive-setup"])
            self.assertIn("distinct origins", err.getvalue())
        self.http.assert_not_called()

    def test_library_name_or_path_collision_is_read_only_by_default(self):
        for folder in [
            self.folder,
            dict(self.folder, Name="Other", Locations=[str(self.media)]),
            dict(self.folder, Name="Other", Locations=[str(self.media.parent)]),
            dict(self.folder, Name="Other", Locations=[str(self.media / "real")]),
            dict(self.folder, CollectionType="tvshows", Locations=[str(self.media), "/real"]),
        ]:
            with self.subTest(folder=folder):
                self.query.return_value = {"Items": [folder]}
                with self.assertRaisesRegex(compare.SetupError, "--allow-destructive-setup"):
                    compare.ensure_local_library("token", self.media)
        self.delete.assert_not_called()
        self.create.assert_not_called()
        self.http.assert_not_called()

    def test_opt_in_replaces_only_the_conflicting_library(self):
        replacement = dict(self.folder, Id="42", CollectionType="tvshows", Locations=[str(self.media)])
        self.query.side_effect = [{"Items": [self.folder]}, {"Items": [replacement]}]
        result = compare.ensure_local_library("token", self.media, allow_destructive_setup=True)
        self.assertEqual(result, "42")
        self.delete.assert_called_once()
        url = urlsplit(self.delete.call_args.args[0])
        self.assertEqual(url.netloc, "local:8096")
        self.assertEqual(parse_qs(url.query)["Id"], ["17"])
        self.create.assert_called_once()

    def test_matching_fixture_is_reused_without_writes(self):
        self.folder.update(CollectionType="tvshows", Locations=[str(self.media)])
        self.assertEqual(compare.ensure_local_library("token", self.media), "17")
        self.delete.assert_not_called()
        self.create.assert_not_called()

    @patch("requests.post")
    def test_refresh_scoped_to_resolved_fixture(self, post):
        self.folder.update(Id=None, ItemId="42", CollectionType="tvshows", Locations=[str(self.media)])
        media_dir = Mock()
        media_dir.resolve.return_value = self.media
        post.return_value.status_code = 204
        with (
            patch.dict(compare.os.environ),
            patch.multiple(
                compare,
                MEDIA_SOURCE=Mock(),
                MEDIA_DIR=media_dir,
                seed_admin=Mock(return_value=("token", {})),
                link_media_sample=Mock(),
                ensure_local_test_user=Mock(return_value="7"),
                wait_for_local_item=Mock(side_effect=TimeoutError("stop after refresh")),
            ),
            self.assertRaisesRegex(TimeoutError, "stop after refresh"),
        ):
            compare.run_comparison(allow_destructive_setup=False)
        post.assert_called_once()
        url = urlsplit(post.call_args.args[0])
        self.assertEqual(url.path, "/Library/Refresh")
        self.assertEqual(parse_qs(url.query), {"LibraryId": ["42"], "api_key": ["token"]})

    def test_unresolved_fixture_never_refreshes(self):
        self.folder.update(Id=None, CollectionType="tvshows", Locations=[str(self.media)])
        for responses in [
            [{"Items": [self.folder]}],
            [{"Items": []}, {"Items": []}],
            [{"Items": []}, {"Items": [dict(self.folder, Id="42", Locations=["/real"])]}],
        ]:
            with self.subTest(responses=responses), self.assertRaises(compare.SetupError):
                self.query.side_effect = responses
                compare.ensure_local_library("token", self.media)
        for library_id in (None, "", "  "):
            with self.assertRaises(compare.SetupError):
                compare.trigger_scan("token", library_id)
        self.http.assert_not_called()

    @patch.object(compare, "run", return_value="test-hash")
    @patch.object(compare, "psql", return_value="")
    @patch.object(compare, "authenticate_local")
    def test_admin_conflict_is_atomic_and_requires_opt_in(self, login, sql, _run):
        rejected = compare.requests.HTTPError(response=Mock(status_code=401))
        login.side_effect = [rejected, rejected, ("token", {})]
        with self.assertRaisesRegex(compare.SetupError, "--allow-destructive-setup"):
            compare.seed_admin()
        statement = sql.call_args.args[0]
        self.assertIn("ON CONFLICT DO NOTHING", statement)
        self.assertNotIn("UPDATE", statement)
        sql.return_value = "1"
        self.assertEqual(compare.seed_admin(allow_destructive_setup=True), ("token", {}))
        self.assertIn("ON CONFLICT (name) DO UPDATE", sql.call_args.args[0])

    @patch.object(compare, "DATABASE_URL", "")
    def test_login_failure_cannot_seed_an_implicit_database(self):
        with patch.object(compare, "run") as run, patch.object(compare, "psql") as sql:
            self.http.side_effect = compare.requests.HTTPError(response=Mock(status_code=401))
            with self.assertRaisesRegex(compare.SetupError, "COMPARE_DATABASE_URL"):
                compare.seed_admin(allow_destructive_setup=True)
            run.assert_not_called()
            sql.assert_not_called()

    def test_transport_error_never_seeds_an_admin(self):
        with patch.object(compare, "run") as run, patch.object(compare, "psql") as sql:
            self.http.side_effect = compare.requests.ConnectionError()
            with self.assertRaises(compare.requests.ConnectionError):
                compare.seed_admin(allow_destructive_setup=True)
            run.assert_not_called()
            sql.assert_not_called()


if __name__ == "__main__":
    unittest.main()
