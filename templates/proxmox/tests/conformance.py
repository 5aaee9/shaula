"""Run with Python 3.10+, PyYAML, OpenSSL and a real Terraform/provider binary.

All API traffic goes to a temporary local TLS mock. No real VM is provisioned.
Generated plans use only synthetic credentials and can be retained for the
Shaula plan-admission tests with --output-dir.
"""

import argparse
import base64
import json
import shutil
import ssl
import subprocess
import tempfile
import threading
from pathlib import Path

import yaml
from mock_pve import MockPve


def run(args, cwd, success=True):
    result = subprocess.run(
        args,
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
        timeout=120,
    )
    if (result.returncode == 0) != success:
        raise AssertionError(result.stdout + result.stderr)
    return result.stdout + result.stderr


def check_plan(plan, launch_script):
    resources = {
        item["address"]: item["values"]
        for item in plan["planned_values"]["root_module"]["resources"]
    }
    iso = resources["proxmox_nocloud_iso.bootstrap"]
    vm = resources["proxmox_qemu_vm.runner"]
    assert vm["node"] == iso["node"] == "pve-test"
    assert vm["clone"]["source_vmid"] == 9000 and not vm["clone"]["full"]
    assert vm["vm_id_start"] == 100 and iso["storage"] == "local"
    assert (
        vm["start_on_create"]
        and vm["stop_on_destroy"]
        and not vm["onboot"]
        and not vm["protection"]
    )
    assert vm["nocloud_cdrom_slot"] == "ide2" and list(vm["disk"]) == ["ide2"]
    assert vm["disk"]["ide2"]["media"] == "cdrom"
    assert (
        vm["name"] == "shaula-test-generation"
        and iso["filename"] == "shaula-test-generation.iso"
    )
    assert yaml.safe_load(iso["meta_data"])["instance-id"] == vm["name"]
    assert yaml.safe_load(iso["network_config"])["ethernets"]["runner"] == {
        "dhcp4": True,
        "match": {"name": "e*"},
    }
    cloud = yaml.safe_load(iso["user_data"])
    files = {item["path"]: item for item in cloud["write_files"]}
    launch = files["/var/lib/shaula/launch"]
    assert base64.b64decode(launch["content"]).decode() == launch_script
    assert launch["permissions"] == "0700" and launch["owner"] == "root:root"
    assert "synthetic=secret" not in iso["user_data"]
    assert base64.b64decode(files["/var/lib/shaula/pre-start"]["content"]) == b""
    assert all(check["status"] == "pass" for check in plan.get("checks", []))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--terraform", required=True)
    parser.add_argument("--openssl", default="openssl")
    parser.add_argument(
        "--plugin-dir", help="Optional local Terraform filesystem provider mirror"
    )
    parser.add_argument(
        "--output-dir",
        type=Path,
        help="Retain synthetic create/destroy plans and apply state JSON",
    )
    args = parser.parse_args()
    server = MockPve()
    with tempfile.TemporaryDirectory(prefix="shaula-proxmox-conformance-") as temporary:
        root = Path(temporary)
        module = root / "module"
        shutil.copytree(
            Path(__file__).resolve().parents[1],
            module,
            ignore=shutil.ignore_patterns("tests", ".terraform"),
        )
        run(
            [
                args.openssl,
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
                "-days",
                "1",
                "-subj",
                "/CN=localhost",
            ],
            root,
        )
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(root / "cert.pem", root / "key.pem")
        server.socket = context.wrap_socket(server.socket, server_side=True)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        terraform = [args.terraform]
        init = ["init", "-backend=false", "-lockfile=readonly", "-no-color"]
        if args.plugin_dir:
            init.append(f"-plugin-dir={args.plugin_dir}")
        try:
            run(terraform + init, module)
            run(terraform + ["validate", "-no-color"], module)
            jit = "synthetic-jit-'\"-$()-not-a-real-credential"
            launch_script = "#!/bin/bash\nset -euo pipefail\necho synthetic-launch\n"
            envelope = {
                "contract_version": 1,
                "generation": {
                    "id": "test-generation-id",
                    "generation_name": "shaula-test-generation",
                },
                "jit_config": jit,
                "vm_bootstrap": {"launch_script": launch_script},
                "bindings_digest": "synthetic-bindings-digest",
                "bindings": {
                    "proxmox_host": f"https://127.0.0.1:{server.server_port}",
                    "proxmox_token": "test@pve!shaula=synthetic=secret",
                },
                "parameters": {"cpu_cores": 2, "memory_mb": 4096},
            }

            def inputs():
                (module / "inputs.auto.tfvars.json").write_text(
                    json.dumps({"shaula": envelope}), encoding="utf-8"
                )

            def plan(name, *options):
                run(
                    terraform
                    + [
                        "plan",
                        "-no-color",
                        "-input=false",
                        f"-out={name}.plan",
                        *options,
                    ],
                    module,
                )
                value = json.loads(
                    run(terraform + ["show", "-json", f"{name}.plan"], module)
                )
                if args.output_dir:
                    args.output_dir.mkdir(parents=True, exist_ok=True)
                    (args.output_dir / f"{name}.json").write_text(
                        json.dumps(value, indent=2) + "\n", encoding="utf-8"
                    )
                return value

            inputs()
            # Negative inventory goes through the actual provider's filtering.
            for inventory in ([], [server.template(9000), server.template(9001)]):
                server.inventory = inventory
                failure = run(
                    terraform + ["plan", "-no-color", "-input=false"],
                    module,
                    success=False,
                )
                assert "exactly one visible Proxmox template VM" in failure
                assert not server.events
            server.inventory = [server.template(9000)]
            for key, value in (
                ("proxmox_vmid_begin", 99),
                ("proxmox_vmid_begin", 100.5),
                ("proxmox_token", "malformed"),
                ("proxmox_host", "http://example.test:8006"),
            ):
                original = dict(envelope["bindings"])
                envelope["bindings"][key] = value
                inputs()
                run(
                    terraform + ["plan", "-no-color", "-input=false"],
                    module,
                    success=False,
                )
                assert not server.events
                envelope["bindings"] = original
            inputs()
            create = plan("create")
            check_plan(create, launch_script)
            vm_values = next(
                item["values"]
                for item in create["planned_values"]["root_module"]["resources"]
                if item["address"] == "proxmox_qemu_vm.runner"
            )
            assert vm_values["cores"] == 2 and vm_values["memory"] == 4096
            envelope["parameters"] = {"cpu_cores": 8, "memory_mb": 16384}
            inputs()
            sized = plan("custom-size")
            sized_vm = next(
                item["values"]
                for item in sized["planned_values"]["root_module"]["resources"]
                if item["address"] == "proxmox_qemu_vm.runner"
            )
            assert sized_vm["cores"] == 8 and sized_vm["memory"] == 16384
            envelope["parameters"] = {"cpu_cores": 2, "memory_mb": 4096}
            inputs()
            # Publisher code is literal data; Terraform must not interpret the
            # shell's dollar syntax or offer it the JIT configuration.
            body = "printf '%s\\n' '${not_a_terraform_variable} $(not_a_terraform_command)'"
            envelope["bindings"]["proxmox_cloud_init_cmd"] = body
            inputs()
            custom = plan("custom-hook")
            seed = next(
                item
                for item in custom["planned_values"]["root_module"]["resources"]
                if item["address"] == "proxmox_nocloud_iso.bootstrap"
            )
            hook = next(
                item
                for item in yaml.safe_load(seed["values"]["user_data"])["write_files"]
                if item["path"] == "/var/lib/shaula/pre-start"
            )
            assert base64.b64decode(hook["content"]).decode() == body
            del envelope["bindings"]["proxmox_cloud_init_cmd"]
            inputs()
            run(
                terraform + ["apply", "-no-color", "-input=false", "create.plan"],
                module,
            )
            assert server.events == ["upload", "clone", "attach", "start"], (
                server.events
            )
            # Failed-Create discover module (reconcile/main.tf) must apply the
            # same optional binding defaults as main.tf (molecule, 2026-12-11:
            # omitting proxmox_iso_storage failed reconcile.discover forever)
            # and accept the full protected input envelope with extra fields.
            reconcile = root / "reconcile"
            shutil.copytree(module / "reconcile", reconcile)
            shutil.copy2(module / ".terraform.lock.hcl", reconcile / ".terraform.lock.hcl")
            reconcile_envelope = {
                **envelope,
                "generation": {**envelope["generation"], "fleet_key": "pve-pool"},
                "bindings": {**envelope["bindings"], "proxmox_vmid_begin": 100},
            }
            (reconcile / "shaula.tfvars.json").write_text(
                json.dumps({"shaula": reconcile_envelope}), encoding="utf-8"
            )
            run(terraform + init, reconcile)
            run(
                terraform
                + [
                    "plan",
                    "-no-color",
                    "-input=false",
                    "-var-file=shaula.tfvars.json",
                    "-out=discover.plan",
                ],
                reconcile,
            )
            discover_plan = json.loads(
                run(terraform + ["show", "-json", "discover.plan"], reconcile)
            )
            discover = discover_plan["planned_values"]["outputs"]["shaula_discover"]["value"]
            assert discover["generation_id"] == "test-generation-id", discover
            roles = {role["role"]: role["resources"] for role in discover["roles"]}
            assert roles["bootstrap"] == [
                {"address": "proxmox_nocloud_iso.bootstrap", "import_id": None}
            ], roles
            assert roles["runner"] == [
                {"address": "proxmox_qemu_vm.runner", "import_id": f"pve-test/{next(iter(server.vms))}"}
            ], roles
            assert server.events == ["upload", "clone", "attach", "start"]
            if args.output_dir:
                (args.output_dir / "state.json").write_text(
                    run(terraform + ["show", "-json"], module), encoding="utf-8"
                )
                # The raw v4 document Shaula itself reads via `state pull`.
                (args.output_dir / "state-pull.json").write_text(
                    run(terraform + ["state", "pull"], module), encoding="utf-8"
                )
            # VMID reuse (molecule, 2026-10-16): another Generation's VM now
            # holds this VMID. Provider 0.7.1 checks the recorded name, so
            # refresh drops the foreign VM exactly like a vanished one instead
            # of adopting it (0.5.1 planned its deletion). Planning has no
            # side effects.
            (vmid,) = server.vms
            owned = server.vms[vmid]["config"]["name"]
            server.vms[vmid]["config"]["name"] = "shaula-other-generation"
            reused = plan("destroy-reused", "-destroy")
            for section in (
                reused["resource_changes"],
                reused["prior_state"]["values"]["root_module"]["resources"],
            ):
                assert [
                    item["address"] for item in section if item["mode"] == "managed"
                ] == ["proxmox_nocloud_iso.bootstrap"]
            assert server.events == ["upload", "clone", "attach", "start"]
            server.vms[vmid]["config"]["name"] = owned
            # A VM that vanished out of band (or, from provider 0.7.1, one
            # replaced by a VMID reuse) is dropped by refresh: a -destroy plan
            # omits it from both resource_changes and its refreshed
            # prior_state (it records no resource_drift).
            vm = server.vms.pop(vmid)
            vanished = plan("destroy-vanished", "-destroy")
            for section in (
                vanished["resource_changes"],
                vanished["prior_state"]["values"]["root_module"]["resources"],
            ):
                assert [
                    item["address"] for item in section if item["mode"] == "managed"
                ] == ["proxmox_nocloud_iso.bootstrap"]
            assert server.events == ["upload", "clone", "attach", "start"]
            server.vms[vmid] = vm
            # Shaula retains exact state and uses a saved destroy plan. The
            # managed precondition may be unknown only on deleted resources.
            # Source-template deletion must not prevent owned-resource cleanup.
            server.inventory = []
            destroy = plan("destroy", "-destroy")
            changes = [
                item
                for item in destroy["resource_changes"]
                if item["mode"] == "managed"
            ]
            assert len(changes) == 2 and all(
                item["change"]["actions"] == ["delete"] for item in changes
            )
            assert all(
                check["status"] == "pass" or check["address"].get("mode") == "managed"
                for check in destroy.get("checks", [])
            )
            run(
                terraform + ["apply", "-no-color", "-input=false", "destroy.plan"],
                module,
            )
            assert server.events == [
                "upload",
                "clone",
                "attach",
                "start",
                "stop",
                "vm-delete",
                "iso-delete",
            ], server.events
            assert not server.vms and not server.isos and not server.failures, (
                server.failures
            )
            state = json.loads(run(terraform + ["show", "-json"], module))
            assert (
                not state.get("values", {}).get("root_module", {}).get("resources", [])
            )
            # Applying a saved Destroy plan whose refresh dropped a vanished
            # VM deletes only the ISO and ends with the empty state Shaula's
            # Destroy requires.
            server.inventory = [server.template(9000)]
            run(
                terraform + ["apply", "-auto-approve", "-no-color", "-input=false"],
                module,
            )
            server.vms.clear()
            server.events.clear()
            run(
                terraform
                + ["plan", "-destroy", "-no-color", "-input=false", "-out=gone.plan"],
                module,
            )
            run(terraform + ["apply", "-no-color", "-input=false", "gone.plan"], module)
            assert server.events == ["iso-delete"], server.events
            assert not run(terraform + ["state", "list"], module).strip()
            assert not server.isos and not server.failures, server.failures
            print(
                "PASS: real Terraform/provider create and destroy, six negative plans, literal hook/JIT rendering, API token splitting, variable Fleet hardware, lifecycle ordering and empty final state"
            )
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=5)


if __name__ == "__main__":
    main()
