#!/usr/bin/env python3
# pyright: reportPrivateUsage=false

import json
import sys
import unittest
from pathlib import Path

import yaml

sys.path.insert(0, str(Path(__file__).parent))
from nvx_tools import (  # noqa: E402
    ci,
)
from nvx_tools.build_constants import (  # noqa: E402
    BuildConstants,
)
from nvx_tools_testing import composite_action_steps as _composite_action_steps
from nvx_tools_testing import (
    expression_conjuncts as _expression_conjuncts,
)
from nvx_tools_testing import workflow_job as _workflow_job
from nvx_tools_testing import workflow_step as _workflow_step
from nvx_tools_testing import (
    yaml_scalar as _yaml_scalar,
)


class CiConfigurationTests(unittest.TestCase):
    def test_development_release_requires_successful_crate_checks(self):
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        release_job = _workflow_job(workflow, "release")
        predicate = release_job.split("    if:", 1)[1].split("    runs-on:", 1)[0]
        self.assertIn("      - nvx\n", release_job)
        self.assertIn("needs.nvx.result == 'success' &&", predicate)
        self.assertNotIn("needs.nvx.result == 'skipped'", predicate)

    def test_crate_package_job_builds_the_package_without_publishing_it(self):
        # doc/ci.md, "crates.io releases": only a full run of dev packages the
        # nvx crate, after Required status check, which fails unless every
        # job of the full matrix succeeded. The job that builds the package,
        # and so runs build scripts and procedural macros, cannot publish.
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        job = yaml.safe_load(workflow)["jobs"]["crate-package"]
        self.assertEqual(job["needs"], ["required-status-check"])
        condition = " ".join(job["if"].split())
        for clause in (
            "${{ always() && !cancelled() &&",
            "( github.event_name == 'schedule' || "
            "github.event_name == 'workflow_dispatch' ) &&",
            "github.ref == 'refs/heads/dev' &&",
            "needs.required-status-check.result == 'success' }}",
        ):
            with self.subTest(clause=clause):
                self.assertIn(clause, condition)
        self.assertNotIn("push", condition)
        self.assertNotIn("pull_request", condition)
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertEqual(job["permissions"], {"contents": "read"})
        self.assertNotIn("environment", job)
        self.assertEqual(
            job["outputs"],
            {
                output: f"${{{{ steps.crate.outputs.{output} }}}}"
                for output in ("publish", "version", "sha256", "url")
            },
        )
        steps = job["steps"]
        self.assertEqual(
            [step["name"] for step in steps],
            [
                "Checkout",
                "Install the pinned Rust release",
                "Package, check, and build the nvx crate",
            ],
        )
        checkout, toolchain, package = steps
        # The history holds the commits of the published versions.
        self.assertEqual(
            checkout["with"], {"fetch-depth": 0, "persist-credentials": False}
        )
        self.assertIn("rust-toolchain.toml", toolchain["run"])
        self.assertIn(
            '"RUSTUP_TOOLCHAIN=${toolchain}" >> "${GITHUB_ENV}"', toolchain["run"]
        )
        self.assertEqual(package["id"], "crate")
        self.assertIn("python3 -u scripts/publish_nvx_crate.py package", package["run"])

    def test_crate_release_job_publishes_the_package_without_building_it(self):
        # The publish job holds the right to publish, so it runs no build: it
        # packs the package job's bytes again, and only its publish step sees
        # the registry token.
        workflow = (
            BuildConstants.REPO_ROOT / ".github" / "workflows" / "ci.yml"
        ).read_text(encoding="utf-8")
        job = yaml.safe_load(workflow)["jobs"]["crate-release"]
        self.assertEqual(job["needs"], ["crate-package"])
        condition = " ".join(job["if"].split())
        for clause in (
            "${{ always() && !cancelled() &&",
            "( github.event_name == 'schedule' || "
            "github.event_name == 'workflow_dispatch' ) &&",
            "github.ref == 'refs/heads/dev' &&",
            "needs.crate-package.result == 'success' &&",
            "needs.crate-package.outputs.publish == 'true' }}",
        ):
            with self.subTest(clause=clause):
                self.assertIn(clause, condition)
        self.assertEqual(job["runs-on"], "ubuntu-latest")
        self.assertEqual(job["permissions"], {"contents": "read", "id-token": "write"})
        self.assertEqual(
            job["environment"],
            {"name": "crates-io", "url": "${{ needs.crate-package.outputs.url }}"},
        )
        self.assertEqual(
            job["concurrency"], {"group": "crate-release", "cancel-in-progress": False}
        )
        steps = job["steps"]
        self.assertEqual(
            [step["name"] for step in steps],
            [
                "Checkout",
                "Install the pinned Rust release",
                "Check the nvx package",
                "Authenticate with crates.io",
                "Publish the nvx crate",
            ],
        )
        checkout, toolchain, check, authenticate, publish = steps
        self.assertEqual(
            checkout["with"], {"fetch-depth": 0, "persist-credentials": False}
        )
        self.assertIn("rust-toolchain.toml", toolchain["run"])
        self.assertEqual(check["id"], "check")
        # The package job's outputs reach the script as variables, never as
        # text that the shell would parse.
        self.assertEqual(
            check["env"],
            {
                "CRATE_VERSION": "${{ needs.crate-package.outputs.version }}",
                "CRATE_SHA256": "${{ needs.crate-package.outputs.sha256 }}",
            },
        )
        for argument in (
            "python3 -u scripts/publish_nvx_crate.py prepare",
            '--crate-version "${CRATE_VERSION}"',
            '--sha256 "${CRATE_SHA256}"',
        ):
            self.assertIn(argument, check["run"])
        self.assertRegex(
            authenticate["uses"], r"^rust-lang/crates-io-auth-action@[0-9a-f]{40}$"
        )
        self.assertEqual(authenticate["id"], "auth")
        self.assertIn("python3 -u scripts/publish_nvx_crate.py publish", publish["run"])
        for step in (authenticate, publish):
            self.assertEqual(step["if"], "steps.check.outputs.upload == 'true'")
        self.assertEqual(
            publish["env"], {"CARGO_REGISTRY_TOKEN": "${{ steps.auth.outputs.token }}"}
        )
        for step in steps:
            with self.subTest(step=step["name"]):
                self.assertNotIn("${{", step.get("run", ""))
                self.assertNotIn("cargo build", step.get("run", ""))
                self.assertNotIn(" package", step.get("run", ""))
                self.assertFalse(step.get("uses", "").startswith("./"))
                if step is not publish:
                    self.assertNotIn("CARGO_REGISTRY_TOKEN", step.get("env", {}))
        self.assertEqual(workflow.count("CARGO_REGISTRY_TOKEN"), 1)
        self.assertEqual(workflow.count("steps.auth.outputs.token"), 1)

    def test_only_the_crate_release_can_request_an_oidc_token(self):
        # crates.io trusts the OpenID Connect token of ci.yml's jobs in the
        # crates-io environment, so no other job may request one or deploy
        # to it.
        holders: set[str] = set()
        environments: set[str] = set()
        workflows = BuildConstants.REPO_ROOT / ".github" / "workflows"
        for path in sorted(workflows.glob("*.yml")):
            parsed = yaml.safe_load(path.read_text(encoding="utf-8"))
            scopes = {"(workflow)": parsed, **parsed.get("jobs", {})}
            for scope, definition in scopes.items():
                permissions = definition.get("permissions")
                if permissions == "write-all" or (
                    isinstance(permissions, dict) and "id-token" in permissions
                ):
                    holders.add(f"{path.name}:{scope}")
                if "environment" in definition:
                    environments.add(f"{path.name}:{scope}")
        self.assertEqual(holders, {"ci.yml:crate-release"})
        self.assertEqual(environments, {"ci.yml:crate-release"})

    def test_pull_requests_package_releases_that_only_dev_uploads(self):
        # Pull requests package and archive each platform's release, which
        # proves that it builds; only a dev push uploads it for publication.
        github = BuildConstants.REPO_ROOT / ".github"
        packaging = (github / "workflows" / "package-platform.yml").read_text(
            encoding="utf-8"
        )
        package = (github / "actions" / "package-release" / "action.yml").read_text(
            encoding="utf-8"
        )
        step = _workflow_step(packaging, "package", "Package release")
        self.assertNotIn("        if:", step)
        self.assertIn(
            "          upload: ${{ github.event_name == 'push' && "
            "github.ref == 'refs/heads/dev' }}",
            step,
        )
        steps = _composite_action_steps(package)
        names = [_yaml_scalar(step, "name") for step in steps]
        for name, operating_system in (
            ("Upload Linux release", "runner.os != 'Windows'"),
            ("Upload Windows release", "runner.os == 'Windows'"),
        ):
            with self.subTest(step=name):
                self.assertEqual(
                    _yaml_scalar(steps[names.index(name)], "if"),
                    f"{operating_system} && inputs.upload == 'true'",
                )
        for name in ("Package Linux release", "Package Windows release"):
            self.assertNotIn("upload", _yaml_scalar(steps[names.index(name)], "if"))
            self.assertIn("--binary-only", steps[names.index(name)])
            self.assertIn("archive-release", steps[names.index(name)])

    def test_ci_packages_each_platform_beside_its_benchmarks(self):
        # Packaging takes no hypervisor, so a GitHub-hosted job of the
        # backend's OS packages each backend's release from the OpenVMM build
        # that its platform jobs, one per CPU vendor, measure, beside them.
        # The platform jobs wait only for the kernel and the Alpine initramfs,
        # which they boot, and their OpenVMM producer, and not for the Ubuntu
        # and Azure Linux images or the nvx that only the package ships, so
        # that their benchmark runners start as soon as they can (#982).
        github = BuildConstants.REPO_ROOT / ".github"
        workflow = (github / "workflows" / "ci.yml").read_text(encoding="utf-8")
        jobs = yaml.safe_load(workflow)["jobs"]
        packaging = (github / "workflows" / "package-platform.yml").read_text(
            encoding="utf-8"
        )
        backends = {
            "kvm": (
                "package-kvm",
                "linux-kvm",
                "ubuntu-latest",
                "build-openvmm-linux-gnu",
                "openvmm-linux-gnu",
                "build-nvx-linux-musl",
            ),
            "mshv": (
                "package-mshv",
                "linux-mshv",
                "ubuntu-latest",
                "build-openvmm-linux-musl",
                "openvmm-linux-musl",
                "build-nvx-linux-musl",
            ),
            "whp": (
                "package-whp",
                "windows-whp",
                "windows-latest",
                "build-openvmm-windows-msvc",
                "openvmm-windows-msvc",
                "build-nvx-windows-msvc",
            ),
        }
        platforms = {
            "platform-kvm": backends["kvm"],
            "platform-mshv": backends["mshv"],
            "platform-whp": backends["whp"],
            "platform-kvm-amd": backends["kvm"],
            "platform-mshv-amd": backends["mshv"],
            "platform-whp-amd": backends["whp"],
        }
        self.assertEqual(tuple(platforms), ci.REQUIRED_CI_PLATFORM_JOBS)
        self.assertEqual(
            tuple(package for package, *_ in backends.values()),
            ci.REQUIRED_CI_PACKAGE_JOBS,
        )
        for platform_job, (
            package_job,
            release_platform,
            runner,
            producer,
            artifact,
            nvx_build,
        ) in platforms.items():
            with self.subTest(platform=platform_job):
                self.assertIn(package_job, ci.REQUIRED_CI_RESULT_ENVIRONMENTS)
                platform = jobs[platform_job]
                package = jobs[package_job]
                self.assertEqual(
                    platform["needs"], ["artifacts", producer, "openvmm-changes"]
                )
                self.assertEqual(
                    package["needs"],
                    [
                        "artifacts",
                        "distro-artifacts",
                        producer,
                        nvx_build,
                        "openvmm-changes",
                    ],
                )
                self.assertEqual(platform["with"]["openvmm-artifact"], artifact)
                self.assertNotIn("release-platform", platform["with"])
                self.assertEqual(
                    package["uses"], "./.github/workflows/package-platform.yml"
                )
                self.assertEqual(json.loads(package["with"]["runner"]), [runner])
                self.assertEqual(package["with"]["release-platform"], release_platform)
                self.assertEqual(package["with"]["openvmm-artifact"], artifact)
                # A package job runs for the changes, events, and repositories
                # for which its platform job runs, once the images and the
                # nvx that only the package ships are ready too.
                self.assertEqual(
                    set(_expression_conjuncts(str(package["if"]))),
                    set(_expression_conjuncts(str(platform["if"])))
                    | {
                        "needs.distro-artifacts.result == 'success'",
                        f"needs.{nvx_build}.result == 'success'",
                    },
                )
        # The package jobs take no hypervisor and no benchmark runner.
        self.assertIn("    runs-on: ${{ fromJSON(inputs.runner) }}\n", packaging)
        self.assertNotIn("validate-runner", packaging)
        # The release ships the packages, and the performance results are
        # recorded for a commit only when it could be released.
        for consumer in ("release", "performance-record", "required-status-check"):
            job = _workflow_job(workflow, consumer)
            for package_job in ci.REQUIRED_CI_PACKAGE_JOBS:
                with self.subTest(consumer=consumer, package=package_job):
                    self.assertIn(f"      - {package_job}\n", job)
                    if consumer != "required-status-check":
                        self.assertIn(f"needs.{package_job}.result == 'success'", job)

    def test_release_actions_use_deterministic_immutable_tooling(self):
        package_action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "package-release"
            / "action.yml"
        ).read_text(encoding="utf-8")
        publish_action = (
            BuildConstants.REPO_ROOT
            / ".github"
            / "actions"
            / "publish-development-release"
            / "action.yml"
        ).read_text(encoding="utf-8")

        package_steps = yaml.safe_load(package_action)["runs"]["steps"]
        arm_condition = "runner.os == 'Windows' && inputs.architecture == 'aarch64'"
        self.assertEqual(
            sum(
                step.get("run", "").count("archive-release")
                for step in package_steps
                if step.get("if") != arm_condition
            ),
            2,
        )
        arm_archive = [
            step
            for step in package_steps
            if step.get("if") == arm_condition
            and "archive-release" in step.get("run", "")
        ]
        self.assertEqual(len(arm_archive), 1)
        self.assertEqual(arm_archive[0]["shell"], "python {0}")
        self.assertIn('"--architecture", "aarch64"', arm_archive[0]["run"])
        self.assertIn(
            "python scripts\\nvx.py materialize-kernel-provenance-inputs",
            package_action,
        )
        self.assertLess(
            package_action.index(
                "python scripts\\nvx.py materialize-kernel-provenance-inputs"
            ),
            package_action.index("- name: Package Windows release"),
        )
        self.assertNotIn("git checkout-index", package_action)
        self.assertNotIn("tar -czf", package_action)
        self.assertNotIn("Compress-Archive", package_action)
        self.assertIn(
            "python3 -u scripts/publish_development_release.py",
            publish_action,
        )
        self.assertNotIn("--clobber", publish_action)


if __name__ == "__main__":
    unittest.main()
