import unittest
from pathlib import Path


WORKFLOW_PATH = Path('.github/workflows/ci.yml')
CACHE_WORKFLOW_PATH = Path('.github/workflows/cache.yml')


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


class ReleaseWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.workflow = WORKFLOW_PATH.read_text(encoding='utf-8')
        cls.lines = cls.workflow.splitlines()
        cls.verify_job = indented_block(cls.workflow, '  verify:', 2)
        cls.deb_job = indented_block(cls.workflow, '  package-deb-and-tarball:', 2)
        cls.publish_job = indented_block(cls.workflow, '  publish-release:', 2)
        cls.cache_workflow = CACHE_WORKFLOW_PATH.read_text(encoding='utf-8')

    def test_dependency_resolution_runs_in_the_verified_build_job(self):
        verify_text = '\n'.join(self.verify_job)
        package_text = '\n'.join(self.deb_job)

        self.assertIn('if ldd "$BINARY" | grep -Fq \'not found\'; then', verify_text)
        self.assertIn('readelf -d "$BINARY" | grep -Fq \'[libasound.so.2]\'', verify_text)
        self.assertIn('readelf -d "$BINARY" | grep -Fq \'[libpipewire-0.3.so.0]\'', verify_text)
        self.assertNotIn('ldd "$BINARY"', package_text)

    def test_deb_and_tarball_keep_audio_linkage_checks(self):
        package_text = '\n'.join(self.deb_job)

        self.assertIn('readelf -d "$BINARY" | grep -Fq "[$library]"', package_text)
        self.assertIn('for library in libasound.so.2 libpipewire-0.3.so.0; do', package_text)
        self.assertIn('libpipewire-0.3-0t64 (>= 0.3.50) | libpipewire-0.3-0 (>= 0.3.50)', package_text)
        self.assertIn('libasound2t64 | libasound2', package_text)
        self.assertIn('PipeWire client library 0.3.50 or newer.', package_text)

    def test_apt_archive_cache_uses_a_runner_writable_directory(self):
        verify_text = '\n'.join(self.verify_job)

        self.assertIn('mkdir -p "/tmp/neyva-apt-archives/partial"', verify_text)
        self.assertIn('path: /tmp/neyva-apt-archives', verify_text)
        self.assertIn('ubuntu-26.04-x86_64-apt-archives-v3-build-${{ steps.apt-cache-window.outputs.week }}', verify_text)
        self.assertIn('ubuntu-26.04-x86_64-apt-archives-v3-build-', verify_text)
        self.assertIn('sudo chown _apt:root "/tmp/neyva-apt-archives/partial"', verify_text)
        self.assertIn('sudo chmod 0700 "/tmp/neyva-apt-archives/partial"', verify_text)
        self.assertIn('sudo -u _apt test -x "/tmp/neyva-apt-archives/partial"', verify_text)
        self.assertIn('sudo -u _apt test -w "/tmp/neyva-apt-archives/partial"', verify_text)
        self.assertIn('sudo -u _apt touch "/tmp/neyva-apt-archives/partial/.apt-write-test"', verify_text)
        self.assertIn('sudo rm -f "/tmp/neyva-apt-archives/partial/.apt-write-test"', verify_text)
        self.assertIn('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" update', verify_text)
        self.assertIn('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" install', verify_text)
        self.assertIn('sudo chown -R "$(id -u):$(id -g)" "/tmp/neyva-apt-archives"', verify_text)

        self.assertLess(verify_text.index('sudo rm -f "/tmp/neyva-apt-archives/partial/.apt-write-test"'), verify_text.index('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" update'))
        self.assertLess(verify_text.index('sudo chown _apt:root "/tmp/neyva-apt-archives/partial"'), verify_text.index('sudo chmod 0700 "/tmp/neyva-apt-archives/partial"'))
        self.assertLess(verify_text.index('sudo chmod 0700 "/tmp/neyva-apt-archives/partial"'), verify_text.index('sudo -u _apt test -x "/tmp/neyva-apt-archives/partial"'))
        self.assertLess(verify_text.index('sudo rm -f "/tmp/neyva-apt-archives/partial/.apt-write-test"'), verify_text.index('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" update'))
        self.assertLess(verify_text.index('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" install'), verify_text.index('sudo chown -R "$(id -u):$(id -g)" "/tmp/neyva-apt-archives"'))
        self.assertNotIn('/var/cache/apt/archives', verify_text)
        self.assertIn('ubuntu-26.04-x86_64-apt-archives-v3-warm-', verify_text)

    def test_cache_workflow_prewarms_the_ci_apt_archive_cache(self):
        cache_job = '\n'.join(indented_block(self.cache_workflow, '  ubuntu-cache:', 2))

        self.assertIn('path: /tmp/neyva-apt-archives', cache_job)
        self.assertIn('ubuntu-26.04-x86_64-apt-archives-v3-warm-${{ steps.apt-cache-window.outputs.week }}', cache_job)
        self.assertIn('sudo chown _apt:root "/tmp/neyva-apt-archives/partial"', cache_job)
        self.assertIn('sudo chmod 0700 "/tmp/neyva-apt-archives/partial"', cache_job)
        self.assertIn('sudo -u _apt test -x "/tmp/neyva-apt-archives/partial"', cache_job)
        self.assertIn('sudo -u _apt test -w "/tmp/neyva-apt-archives/partial"', cache_job)
        self.assertIn('sudo -u _apt touch "/tmp/neyva-apt-archives/partial/.apt-write-test"', cache_job)
        self.assertIn('sudo rm -f "/tmp/neyva-apt-archives/partial/.apt-write-test"', cache_job)
        self.assertIn('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" update', cache_job)
        self.assertIn('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" --download-only install', cache_job)
        self.assertIn('sudo chown -R "$(id -u):$(id -g)" "/tmp/neyva-apt-archives"', cache_job)
        self.assertNotIn('/var/cache/apt/archives', cache_job)

        self.assertLess(cache_job.index('sudo chown _apt:root'), cache_job.index('sudo apt-get -o'))
        self.assertLess(cache_job.index('sudo chmod 0700'), cache_job.index('sudo -u _apt test -x'))
        self.assertLess(cache_job.index('sudo apt-get -o "Dir::Cache::archives=/tmp/neyva-apt-archives" --download-only install'), cache_job.index('sudo chown -R'))

    def test_ci_can_restore_the_separate_cache_warmer_key(self):
        verify_text = '\n'.join(self.verify_job)
        build_key = 'ubuntu-26.04-x86_64-apt-archives-v3-build-'
        warm_key = 'ubuntu-26.04-x86_64-apt-archives-v3-warm-'

        self.assertIn(build_key, verify_text)
        self.assertIn(warm_key, verify_text)
        self.assertLess(verify_text.index(build_key), verify_text.index(warm_key))

    def test_empty_existing_release_can_receive_assets_without_clobbering(self):
        publish_text = '\n'.join(self.publish_job)

        self.assertIn('existing_release="$(gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --json tagName,isDraft,isPrerelease,assets)"', publish_text)
        self.assertIn('test "$(jq -r \'.tagName\' <<< "$existing_release")" = "$GITHUB_REF_NAME"', publish_text)
        self.assertIn('test "$(jq -r \'.isDraft\' <<< "$existing_release")" = false', publish_text)
        self.assertIn('test "$(jq -r \'.isPrerelease\' <<< "$existing_release")" = "$expected_prerelease"', publish_text)
        self.assertIn('asset_count="$(jq -r \'.assets | length\' <<< "$existing_release")"', publish_text)
        self.assertIn('if [[ "$asset_count" != 0 ]]; then', publish_text)
        self.assertIn('gh release upload "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY"', publish_text)
        self.assertNotIn('--clobber', publish_text)
        self.assertIn('gh release create "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY" --verify-tag --generate-notes --prerelease', publish_text)
        self.assertIn('gh release create "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY" --verify-tag --generate-notes --latest', publish_text)

    def test_release_commands_use_an_explicit_repository_without_checkout(self):
        publish_text = '\n'.join(self.publish_job)

        self.assertNotIn('uses: actions/checkout', publish_text)
        self.assertIn('if gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" >/dev/null 2>&1; then', publish_text)
        self.assertIn('gh release view "$GITHUB_REF_NAME" --repo "$GITHUB_REPOSITORY" --json tagName,isDraft,isPrerelease,assets', publish_text)
        self.assertIn('gh release upload "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY"', publish_text)
        self.assertIn('gh release create "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY" --verify-tag --generate-notes --prerelease', publish_text)
        self.assertIn('gh release create "$GITHUB_REF_NAME" dist/* --repo "$GITHUB_REPOSITORY" --verify-tag --generate-notes --latest', publish_text)

    def test_tarball_compression_and_validation_do_not_close_output_pipes(self):
        package_text = '\n'.join(self.deb_job)

        self.assertIn('TAR_UNCOMPRESSED_PATH="${TAR_PATH%.gz}"', package_text)
        self.assertIn('-cf "$TAR_UNCOMPRESSED_PATH" -C "$RUNNER_TEMP/neyva-tarball" "$ARCHIVE_DIRECTORY"', package_text)
        self.assertIn('gzip -n "$TAR_UNCOMPRESSED_PATH"', package_text)
        self.assertIn('test -s "$TAR_PATH"', package_text)
        self.assertIn('TAR_CONTENTS="$(tar -tzf "$TAR_PATH")"', package_text)
        self.assertIn('grep -Fxq "$path" <<< "$TAR_CONTENTS"', package_text)
        self.assertNotIn('tar -tzf "$TAR_PATH" | grep', package_text)
        self.assertNotIn('|\n            gzip -n > "$TAR_PATH"', package_text)

    def test_release_build_and_publish_stay_tag_push_only(self):
        self.assertIn("  push:\n    tags: ['v*']", self.workflow)
        self.assertNotIn('  workflow_dispatch:', self.workflow)

        condition = "if: github.event_name == 'push' && startsWith(github.ref, 'refs/tags/v')"
        for step in ('Build release binary', 'Verify x86_64 binary and audio linkage', 'Upload tested binary'):
            index = self.lines.index(f'      - name: {step}')
            self.assertEqual(self.lines[index + 1].strip(), condition)

        for job in ('package-deb-and-tarball', 'package-rpm', 'publish-release'):
            block = indented_block(self.workflow, f'  {job}:', 2)
            self.assertTrue(any(condition in line for line in block))


if __name__ == '__main__':
    unittest.main()
