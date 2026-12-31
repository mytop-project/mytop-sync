import unittest
from unittest.mock import Mock
from release_channel import release_identity, publish, require_github

SHA = "a" * 40
REPO = "org/repo"


class ReleasePolicy(unittest.TestCase):
    def test_matching_branch_tags_and_stable_pin(self):
        for branch, expected in (("stable", "v1.2.3"), ("testing", "v1.2.3-testing"), ("unstable", "v1.2.3-unstable")):
            self.assertEqual(release_identity("push", f"refs/heads/{branch}", "1.2.3"), (branch, expected))
        self.assertEqual(release_identity("push", "refs/heads/testing", "1.2.3-pre.1+build"), ("testing", "v1.2.3-pre.1-testing+build"))

    def test_publication_forge(self):
        require_github("https://github.com")
        for server in (None, "", "https://gitea.oniimediaworks.com"):
            with self.assertRaises(ValueError):
                require_github(server)

    def test_reject_other_events_and_refs(self):
        for event, ref in (("push", "refs/heads/develop"), ("push", "refs/tags/stable"), ("workflow_dispatch", "refs/heads/stable"), ("pull_request", "refs/heads/testing")):
            with self.assertRaises(ValueError):
                release_identity(event, ref, "1.2.3")

    def test_create_preview_release_only_after_exact_tag_verification(self):
        fake = Mock(side_effect=[None, "{}", SHA, None, "url", '{"tag_name":"v1.2.3-testing","prerelease":true,"draft":false}'])
        publish(REPO, SHA, "testing", "v1.2.3-testing", fake)
        self.assertIn("--verify-tag", fake.call_args_list[4].args)
        self.assertIn("--prerelease", fake.call_args_list[4].args)
        self.assertIn("--latest=false", fake.call_args_list[4].args)
        self.assertEqual(fake.call_args_list[1].args[-1], "sha=" + SHA)

    def test_existing_release_is_idempotent(self):
        fake = Mock(side_effect=["{}", SHA, '{"tag_name":"v1.2.3","prerelease":false,"draft":false}'])
        publish(REPO, SHA, "stable", "v1.2.3", fake)
        self.assertEqual(fake.call_count, 3)

    def test_collision_refuses_mutation(self):
        fake = Mock(side_effect=["{}", "b" * 40])
        with self.assertRaisesRegex(RuntimeError, "Immutable tag"):
            publish(REPO, SHA, "stable", "v1.2.3", fake)
        self.assertEqual(fake.call_count, 2)

    def test_existing_preview_cannot_be_stable(self):
        fake = Mock(side_effect=["{}", SHA, '{"tag_name":"v1.2.3","prerelease":true,"draft":false}'])
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            publish(REPO, SHA, "stable", "v1.2.3", fake)
        self.assertEqual(fake.call_count, 3)


if __name__ == "__main__":
    unittest.main()
