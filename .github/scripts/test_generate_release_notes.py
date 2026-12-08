from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

from generate_release_notes import credit_original_authors, main


class ReleaseNotesBaselineTests(unittest.TestCase):
    def generate(self, tag, pages, *args):
        with TemporaryDirectory() as directory:
            output = Path(directory) / "notes.md"
            argv = [
                "generate_release_notes.py",
                "--repository",
                "org/repo",
                "--tag",
                tag,
                "--target-commitish",
                "abc123",
                "--output",
                str(output),
                *args,
            ]
            with (
                patch("sys.argv", argv),
                patch("generate_release_notes.api") as api,
            ):
                api.side_effect = (
                    [pages, {"body": "Release notes"}]
                    if pages is not None else [{"body": "Release notes"}]
                )
                main()
                return api.call_args_list

    def test_selects_highest_published_stable_version_below_target(self):
        def release(tag, *, draft=False, prerelease=False):
            return {"tag_name": tag, "draft": draft, "prerelease": prerelease}

        pages = [
            [release("v0.26.99"), release("v0.29.0"), release("v0.28.0")],
            [
                release("v0.27.12", draft=True),
                release("v0.27.11", prerelease=True),
                release("v0.27.10"),
                release("v0.27.9"),
                release("v0.28.0-rc.1"),
            ],
        ]
        calls = self.generate("v0.28.0", pages)
        self.assertEqual(calls[0].kwargs, {"paginate": True})
        self.assertEqual(calls[1].args[1]["previous_tag_name"], "v0.27.10")

    def test_first_stable_release_leaves_baseline_unset(self):
        calls = self.generate("v0.1.0", [[]])
        self.assertNotIn("previous_tag_name", calls[-1].args[1])

    def test_release_candidate_keeps_github_default(self):
        calls = self.generate("v0.28.0-rc.1", None)
        self.assertEqual(len(calls), 1)
        self.assertNotIn("previous_tag_name", calls[0].args[1])

    def test_explicit_baseline_skips_release_lookup(self):
        calls = self.generate("v0.28.0", None, "--previous-tag", "v0.27.0")
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0].args[1]["previous_tag_name"], "v0.27.0")


class ReleaseNotesTests(unittest.TestCase):
    def setUp(self):
        self.pulls = {
            10: {"user": {"login": "alice"}, "labels": [], "body": ""},
            20: {
                "user": {"login": "release[bot]"},
                "labels": [{"name": "automated-cherry-pick"}],
                "body": "# Description\nBackport of #10 to `0.26.x`.",
            },
        }

    def render(self, number, author="release[bot]"):
        body = (
            "## What's Changed\n"
            f"* fix: issue (#99) by @{author} in https://github.com/org/repo/pull/{number}\n"
            "\n**Full Changelog**: https://github.com/org/repo/compare/v1...v2\n"
        )
        return credit_original_authors(body, "org/repo", self.pulls.__getitem__)

    def test_backport_credits_source_and_preserves_links(self):
        result = self.render(20)
        self.assertIn("issue (#99) by @alice in https://github.com/org/repo/pull/20", result)
        self.assertIn("**Full Changelog**: https://github.com/org/repo/compare/v1...v2", result)

    def test_manual_pr_keeps_author(self):
        self.assertIn("by @alice in", self.render(10, "alice"))

    def test_unlabelled_reference_is_not_followed(self):
        self.pulls[20]["labels"] = []
        self.assertIn("by @release[bot] in", self.render(20))

    def test_nested_backport(self):
        self.pulls[30] = dict(self.pulls[20], body="Backport of #20 to `0.25.x`.")
        self.assertIn("by @alice in", self.render(30))

    def test_missing_pr_keeps_github_attribution(self):
        self.pulls[10] = None
        self.assertIn("by @release[bot] in", self.render(10))
        self.assertIn("by @release[bot] in", self.render(20))

    def test_missing_reference_fails(self):
        self.pulls[20]["body"] = None
        with self.assertRaisesRegex(ValueError, "Cannot find original PR"):
            self.render(20)

    def test_cycle_fails(self):
        self.pulls[20]["body"] = "Backport of #20 to `0.26.x`."
        with self.assertRaisesRegex(ValueError, "cycle"):
            self.render(20)


if __name__ == "__main__":
    unittest.main()
