import unittest
from pathlib import Path


WORKFLOW_PATH = Path('.github/workflows/sign-commits.yml')
CI_WORKFLOW_PATH = Path('.github/workflows/ci.yml')


def indented_block(text, heading, indentation):
    lines = text.splitlines()
    try:
        start = lines.index(heading)
    except ValueError:
        raise AssertionError(f'Missing workflow section: {heading}')
    end = len(lines)
    for index in range(start + 1, len(lines)):
        line = lines[index]
        if line.strip() and len(line) - len(line.lstrip(' ')) <= indentation:
            end = index
            break
    return lines[start:end]


class SigningWorkflowCoverageTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = WORKFLOW_PATH.read_text(encoding='utf-8')
        cls.push_block = indented_block(cls.workflow, '  push:', 2)

    def test_push_covers_every_branch_without_exceptions(self):
        branches_index = self.push_block.index('    branches:')
        branch_lines = []
        for line in self.push_block[branches_index + 1:]:
            if line.strip() and len(line) - len(line.lstrip(' ')) <= 4:
                break
            if line.strip():
                branch_lines.append(line.strip())
        self.assertEqual(branch_lines, ['- "**"'])

    def test_push_has_no_additional_filters(self):
        event_keys = [
            line.strip()[:-1]
            for line in self.push_block
            if len(line) - len(line.lstrip(' ')) == 4 and line.rstrip().endswith(':')
        ]
        self.assertEqual(event_keys, ['branches'])

    def test_sign_job_has_no_branch_specific_conditions(self):
        sign_job = indented_block(self.workflow, '  sign:', 2)
        self.assertFalse(any(line.lstrip().startswith('if:') for line in sign_job))
        self.assertNotIn('github.ref_name', self.workflow)

    def test_protected_main_preserves_the_pushed_commit_without_force_push(self):
        main_start = self.workflow.index('if [[ "$branch_ref" == "refs/heads/main" ]]; then')
        main_end = self.workflow.index('\n          else\n', main_start)
        main_block = self.workflow[main_start:main_end]

        self.assertIn('signed_sha="$EXPECTED_SHA"', main_block)
        self.assertIn('preserving pushed commit', main_block)
        self.assertNotIn('git commit --amend', main_block)
        self.assertNotIn('git push --force-with-lease=', main_block)

        verification_start = self.workflow.index('github_verified=false', main_end)
        verification_block = self.workflow[verification_start:]
        self.assertIn('if [[ "$github_verified" != "true" ]]', verification_block)
        self.assertIn('repos/${GITHUB_REPOSITORY}/commits/${signed_sha}', verification_block)
        self.assertIn('expected_sha: ${{ needs.sign.outputs.signed_sha }}', self.workflow)

    def test_non_main_branches_keep_configured_gpg_signing(self):
        main_start = self.workflow.index('if [[ "$branch_ref" == "refs/heads/main" ]]; then')
        main_end = self.workflow.index('\n          else\n', main_start)
        sign_block_end = self.workflow.index('\n          fi\n\n          github_verified=false', main_end)
        sign_block = self.workflow[main_end:sign_block_end]

        self.assertIn('git verify-commit --raw "$EXPECTED_SHA"', sign_block)
        self.assertIn('grep -Fq "[GNUPG:] VALIDSIG $signing_subkey "', sign_block)
        self.assertIn('grep -Fq "[GNUPG:] TRUST_ULTIMATE"', sign_block)
        self.assertIn('git commit --amend --no-edit -S >/dev/null', sign_block)
        self.assertIn('git push --force-with-lease=', sign_block)

    def test_existing_expected_gpg_signature_is_preserved(self):
        self.assertIn('if verification="$(git verify-commit --raw "$EXPECTED_SHA" 2>&1)"; then', self.workflow)
        self.assertIn('signed_sha="$EXPECTED_SHA"', self.workflow)
        self.assertIn('if [[ "$already_signed" != true ]]; then', self.workflow)
        self.assertIn('grep -Fq "[GNUPG:] VALIDSIG $signing_subkey "', self.workflow)
        self.assertIn('grep -Fq "[GNUPG:] TRUST_ULTIMATE"', self.workflow)

        gate = self.workflow.index('if [[ "$already_signed" != true ]]; then')
        amend = self.workflow.index('git commit --amend --no-edit -S >/dev/null')
        push = self.workflow.index('git push --force-with-lease=')
        self.assertLess(gate, amend)
        self.assertLess(amend, push)

    def test_signing_calls_reusable_ci_with_the_signed_sha(self):
        self.assertIn('uses: ./.github/workflows/ci.yml', self.workflow)
        self.assertIn('expected_sha: ${{ needs.sign.outputs.signed_sha }}', self.workflow)
        self.assertIn('steps.sign.outputs.signed_sha', self.workflow)
        self.assertIn('repos/${GITHUB_REPOSITORY}/statuses/${SIGNED_SHA}', self.workflow)


class PullRequestCITriggerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = CI_WORKFLOW_PATH.read_text(encoding='utf-8')
        cls.lines = cls.workflow.splitlines()

    def test_ci_runs_for_pull_requests(self):
        self.assertIn('  pull_request:', self.lines)

    def test_ci_is_reusable_for_an_exact_signed_commit(self):
        self.assertIn('  workflow_call:', self.lines)
        self.assertIn('      expected_sha:', self.lines)
        self.assertIn('        required: true', self.lines)
        self.assertIn('inputs.expected_sha ||', self.workflow)
        self.assertIn('test "$actual_sha" = "$expected_sha"', self.workflow)
        self.assertIn('echo "Validated source commit: $actual_sha"', self.workflow)

    def test_release_binary_steps_remain_tag_push_only(self):
        condition = "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
        for step in ('Build release binary', 'Verify x86_64 binary and audio linkage', 'Upload tested binary'):
            index = self.lines.index(f'      - name: {step}')
            self.assertEqual(self.lines[index + 1].strip(), condition)

    def test_release_packaging_remains_tag_push_only(self):
        condition = "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
        for job in ('package-deb-and-tarball', 'package-rpm', 'publish-release'):
            block = indented_block(self.workflow, f'  {job}:', 2)
            self.assertTrue(any(condition in line for line in block))


if __name__ == '__main__':
    unittest.main()
