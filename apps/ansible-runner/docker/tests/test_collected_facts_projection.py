"""Exercise the real System collector projection with synthetic provider facts."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[4]
PROJECTION = ROOT / "ansible/playbooks/system/auto-update-inventory-payload.yml"
GROUPS = ["platform", "device_type", "serial", "resources", "interfaces", "ip_addresses",
          "mac_addresses", "virtual_disks", "ansible_custom_fields"]


class ProjectionTest(unittest.TestCase):
    def project(self, facts, *, windows=False, disks=None, failed=None, disabled=()):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            variables = {
                "fixture_facts": facts, "piping_inventory_windows": windows,
                "piping_windows_disk_info": disks or {},
                "piping_inventory_provider_failed": failed or {"platform": False, "hardware": False,
                                                                "network": False, "metadata": False},
                "piping_inventory_collect": {group: group not in disabled for group in GROUPS},
                "piping_inventory_group_names": GROUPS,
                "piping_collection_gaps": [], "piping_inventory_observed_at": "2026-01-01T00:00:00Z",
                "piping_source_kind_effective": "virtual_machine",
                "piping_run_group_id": "", "piping_run_id_effective": "",
                "piping_target_id_effective": "", "piping_source_id_effective": "",
                "piping_target_name_effective": "",
            }
            (root / "vars.json").write_text(json.dumps(variables))
            (root / "play.yml").write_text(
                "- hosts: localhost\n  gather_facts: false\n  connection: local\n  tasks:\n"
                f"    - include_tasks: {PROJECTION}\n      vars:\n        ansible_facts: '{{{{ fixture_facts }}}}'\n"
                f"    - copy:\n        dest: {root / 'result.json'}\n"
                "        content: '{{ piping_collected_facts_payload | to_json }}'\n")
            env = dict(os.environ, ANSIBLE_LOCAL_TEMP=str(root / "ansible"), ANSIBLE_NOCOLOR="1",
                       ANSIBLE_FILTER_PLUGINS=str(PROJECTION.parent / "filter_plugins"),
                       PYTHONDONTWRITEBYTECODE="1")
            result = subprocess.run(["ansible-playbook", "-i", "localhost,", str(root / "play.yml"),
                                     "-e", "@" + str(root / "vars.json")], env=env,
                                    text=True, capture_output=True, check=False)
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            return json.loads((root / "result.json").read_text())

    def test_empty_and_missing(self):
        observed = self.project({"interfaces": [], "mounts": []})
        self.assertEqual(observed["interfaces"], [])
        self.assertEqual(observed["virtual_disks"], [])
        self.assertEqual(observed["collection"]["interfaces"]["status"], "complete")
        self.assertEqual(observed["collection"]["virtual_disks"]["status"], "complete")
        missing = self.project({})
        self.assertNotIn("interfaces", missing)
        self.assertNotIn("virtual_disks", missing)
        self.assertEqual(missing["collection"]["interfaces"]["status"], "error")

    def test_linux_projection(self):
        payload = self.project({"interfaces": ["eth0", "lo"], "eth0": {"device": "eth0",
            "ipv4": {"address": "192.0.2.1", "prefix": 24}}, "mounts": [
                {"device": "/dev/vda1", "mount": "/"}, {"device": "tmpfs", "mount": "/run"}]})
        self.assertEqual(payload["interfaces"][0]["addresses"], ["192.0.2.1/24"])
        self.assertNotIn("size_mb", payload["virtual_disks"][0])
        self.assertEqual(payload["collection"]["interfaces"]["reason"], "projection_loss")
        self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "projection_loss")

    def test_windows_volume_and_ambiguity(self):
        payload = self.project({"interfaces": []}, windows=True, disks={"disks": [{"partitions": [
            {"volumes": [{"drive_letter": "C"}, {"drive_letter": "C"}]}]}]})
        self.assertEqual(payload["virtual_disks"], [])
        self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "ambiguous_record")

    def test_failed_disabled_and_invalid(self):
        failed = {"platform": False, "hardware": True, "network": True, "metadata": False}
        payload = self.project({"interfaces": [], "mounts": []}, failed=failed)
        self.assertNotIn("interfaces", payload)
        self.assertNotIn("virtual_disks", payload)
        self.assertEqual(payload["collection"]["interfaces"]["status"], "error")
        disabled = self.project({"interfaces": [], "mounts": []}, disabled=("interfaces", "virtual_disks"))
        self.assertNotIn("interfaces", disabled)
        self.assertNotIn("virtual_disks", disabled)
        malformed = self.project({"interfaces": ["eth0"], "eth0": {"device": "eth0",
            "ipv6": [{"address": "::1"}]}, "mounts": [{"device": "/dev/vda1", "mount": "/"},
                                                          {"device": "/dev/vda1", "mount": "/other"}]})
        self.assertEqual(malformed["collection"]["interfaces"]["reason"], "invalid_record")
        self.assertEqual(malformed["collection"]["virtual_disks"]["reason"], "ambiguous_record")

    def test_complete_nonempty_linux_and_windows(self):
        linux = self.project({"interfaces": ["eth0"], "eth0": {"device": "eth0", "active": True,
            "ipv4": {"address": "192.0.2.1", "prefix": "24"},
            "ipv6": [{"address": "2001:db8::1", "prefix": 64}]},
            "mounts": [{"device": "/dev/vda1", "mount": "/"}]})
        self.assertEqual(linux["collection"]["interfaces"]["status"], "complete")
        self.assertEqual(linux["collection"]["virtual_disks"]["status"], "complete")
        self.assertEqual(linux["interfaces"][0]["addresses"], ["192.0.2.1/24", "2001:db8::1/64"])
        windows = self.project({"interfaces": [{"connection_name": "Ethernet", "ipv6":
            [{"address": "2001:db8::2", "prefix": 64}]}]}, windows=True,
            disks={"disks": [{"partitions": [{"volumes": [{"drive_letter": "C"}]}]}]})
        self.assertEqual(windows["collection"]["interfaces"]["status"], "complete")
        self.assertEqual(windows["collection"]["virtual_disks"]["status"], "complete")
        self.assertEqual(windows["interfaces"][0]["addresses"], ["2001:db8::2/64"])

    def test_invalid_address_retains_other_observations(self):
        payload = self.project({"interfaces": ["eth0", "eth1"],
            "eth0": {"device": "eth0", "ipv4": {"address": "192.0.2.1", "prefix": 24},
                     "ipv6": [{"address": "bad", "prefix": 64}]},
            "eth1": {"device": "eth1"},
            "mounts": [{"device": "/dev/vda1", "mount": "/"}, {"device": None}]})
        self.assertEqual(payload["interfaces"][0]["addresses"], ["192.0.2.1/24"])
        self.assertEqual(len(payload["interfaces"]), 2)
        self.assertEqual(payload["collection"]["interfaces"]["reason"], "invalid_record")
        self.assertEqual(len(payload["virtual_disks"]), 1)
        self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "invalid_record")

    def test_windows_mixed_volumes_and_failed_provider(self):
        disks = {"disks": [{"partitions": [{"volumes": [{"drive_letter": "C"},
                   {"drive_letter": "bad"}, {"drive_letter": "D"}]}]}]}
        payload = self.project({"interfaces": []}, windows=True, disks=disks)
        self.assertEqual([row["name"] for row in payload["virtual_disks"]], ["C:", "D:"])
        self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "invalid_record")
        disks["failed"] = True
        failed = self.project({"interfaces": []}, windows=True, disks=disks)
        self.assertEqual(len(failed["virtual_disks"]), 2)
        self.assertEqual(failed["collection"]["virtual_disks"]["status"], "partial")
        self.assertEqual(failed["collection"]["virtual_disks"]["reason"], "provider_unavailable")

    def test_address_deduplication_is_per_interface(self):
        facts = {"interfaces": ["eth0", "eth1"], "mounts": [],
                 "eth0": {"device": "eth0", "ipv4": {"address": "192.0.2.1", "prefix": 24},
                          "ipv4_secondaries": [{"address": "192.0.2.1", "prefix": 24}]},
                 "eth1": {"device": "eth1", "ipv4": {"address": "192.0.2.1", "prefix": 24}}}
        payload = self.project(facts)
        self.assertEqual([row["addresses"] for row in payload["interfaces"]],
                         [["192.0.2.1/24"], ["192.0.2.1/24"]])
        self.assertEqual(payload["collection"]["interfaces"]["status"], "complete")
        facts["eth0"]["ipv4_secondaries"].append({"address": "192.0.2.1", "prefix": 25})
        payload = self.project(facts)
        self.assertTrue(all("addresses" not in row for row in payload["interfaces"]))
        self.assertEqual(payload["collection"]["interfaces"]["reason"], "ambiguous_record")

    def test_conflicts_are_not_order_dependent(self):
        for reverse in (False, True):
            entries = [
                {"connection_name": "a", "macaddress": "aa:bb:cc:dd:ee:ff",
                 "ipv4": [{"address": "192.0.2.1", "prefix": 24},
                          {"address": "192.0.2.1", "prefix": 25}]},
                {"connection_name": "b", "macaddress": "AA:BB:CC:DD:EE:FF",
                 "ipv4": {"address": "192.0.2.1", "prefix": 24}},
                {"connection_name": "c", "macaddress": "aa:bb:cc:dd:ee:00",
                 "ipv4": {"address": "192.0.2.2", "prefix": 24}},
            ]
            if reverse:
                entries.reverse()
                entries[-1]["ipv4"].reverse()
            payload = self.project({"interfaces": entries}, windows=True, disks={"disks": []})
            rows = {row["name"]: row for row in payload["interfaces"]}
            self.assertNotIn("mac", rows["a"])
            self.assertNotIn("mac", rows["b"])
            self.assertNotIn("addresses", rows["a"])
            self.assertNotIn("addresses", rows["b"])
            self.assertEqual(rows["c"]["mac"], "aa:bb:cc:dd:ee:00")
            self.assertEqual(rows["c"]["addresses"], ["192.0.2.2/24"])
            self.assertEqual(payload["collection"]["interfaces"]["reason"], "ambiguous_record")

    def test_duplicate_child_identities_do_not_choose_first(self):
        for reverse in (False, True):
            entries = [{"connection_name": "a", "mtu": 1200},
                       {"connection_name": "a", "mtu": 1500},
                       {"connection_name": "b", "mtu": 1400}]
            volumes = [{"drive_letter": "C", "size": 1048576},
                       {"drive_letter": "C", "size": 2097152}, {"drive_letter": "D"}]
            mounts = [{"device": "/dev/a", "mount": "/a", "size_total": 1048576},
                      {"device": "/dev/a", "mount": "/b", "size_total": 2097152},
                      {"device": "/dev/c", "mount": "/c"}]
            if reverse:
                entries.reverse(); volumes.reverse(); mounts.reverse()
            payload = self.project({"interfaces": entries}, windows=True,
                disks={"disks": [{"partitions": [{"volumes": volumes}]}]})
            self.assertEqual([row["name"] for row in payload["interfaces"]], ["b"])
            self.assertEqual([row["name"] for row in payload["virtual_disks"]], ["D:"])
            self.assertEqual(payload["collection"]["interfaces"]["reason"], "ambiguous_record")
            self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "ambiguous_record")
            payload = self.project({"interfaces": [], "mounts": mounts})
            self.assertEqual([row["name"] for row in payload["virtual_disks"]], ["/c"])
            self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "ambiguous_record")
            mounts = [{"device": "/dev/a", "mount": "/same", "size_total": 1048576},
                      {"device": "/dev/b", "mount": "/same", "size_total": 2097152},
                      {"device": "/dev/c", "mount": "/c"}]
            if reverse:
                mounts.reverse()
            payload = self.project({"interfaces": [], "mounts": mounts})
            self.assertEqual([row["name"] for row in payload["virtual_disks"]], ["/c"])
            self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "ambiguous_record")

    def test_prefix_conflict_across_interfaces(self):
        for reverse in (False, True):
            entries = [{"connection_name": "a", "ipv4": {"address": "192.0.2.1", "prefix": 24}},
                       {"connection_name": "b", "ipv4": {"address": "192.0.2.1", "prefix": 25}}]
            if reverse:
                entries.reverse()
            payload = self.project({"interfaces": entries}, windows=True, disks={"disks": []})
            self.assertTrue(all("addresses" not in row for row in payload["interfaces"]))
            self.assertEqual(payload["collection"]["interfaces"]["reason"], "ambiguous_record")

    def test_suppressed_interfaces_still_taint_surviving_values(self):
        for reverse in (False, True):
            entries = [
                {"connection_name": "dup", "macaddress": "aa:bb:cc:dd:ee:ff",
                 "ipv4": [{"address": "192.0.2.1", "prefix": 24},
                          {"address": "192.0.2.1", "prefix": 25}]},
                {"connection_name": "dup", "macaddress": "aa:bb:cc:dd:ee:ff",
                 "ipv4": {"address": "192.0.2.1", "prefix": 25}},
                {"connection_name": "other", "macaddress": "aa:bb:cc:dd:ee:ff",
                 "ipv4": {"address": "192.0.2.1", "prefix": 24}},
                {"connection_name": "safe", "macaddress": "aa:bb:cc:dd:ee:01",
                 "ipv4": {"address": "192.0.2.2", "prefix": 24}},
            ]
            if reverse:
                entries.reverse()
            payload = self.project({"interfaces": entries}, windows=True, disks={"disks": []})
            rows = {row["name"]: row for row in payload["interfaces"]}
            self.assertEqual(set(rows), {"other", "safe"})
            self.assertNotIn("mac", rows["other"])
            self.assertNotIn("addresses", rows["other"])
            self.assertEqual(rows["safe"]["mac"], "aa:bb:cc:dd:ee:01")
            self.assertEqual(rows["safe"]["addresses"], ["192.0.2.2/24"])
            self.assertEqual(payload["collection"]["interfaces"]["status"], "partial")

    def test_mount_aggregate_uses_all_device_evidence(self):
        gib = 1024 * 1024 * 1024
        for reverse in (False, True):
            for conflicting in (False, True):
                mounts = [{"device": "/dev/a", "mount": "/a", "size_total": 20 * gib},
                          {"device": "/dev/a", "mount": "/bind", "size_total": (21 if conflicting else 20) * gib},
                          {"device": "/dev/c", "mount": "/c", "size_total": 5 * gib}]
                if reverse:
                    mounts.reverse()
                payload = self.project({"interfaces": [], "mounts": mounts})
                self.assertEqual([row["name"] for row in payload["virtual_disks"]], ["/c"])
                self.assertEqual(payload["collection"]["virtual_disks"]["status"], "partial")
                if conflicting:
                    self.assertNotIn("disk_mb", payload.get("hardware", {}))
                else:
                    self.assertEqual(payload["hardware"]["disk_mb"], 25 * 1024)

    def test_windows_aggregate_requires_all_disk_sizes(self):
        gib = 1024 * 1024 * 1024
        disks = [{"size": 5 * gib, "partitions": []}, {"size": 5 * gib, "partitions": []}]
        payload = self.project({"interfaces": []}, windows=True, disks={"disks": disks})
        self.assertEqual(payload["hardware"]["disk_mb"], 10 * 1024)
        disks.append({"partitions": []})
        payload = self.project({"interfaces": []}, windows=True, disks={"disks": disks})
        self.assertNotIn("disk_mb", payload.get("hardware", {}))

    def test_oversize_labels_and_descriptions_preserve_children(self):
        payload = self.project({"interfaces": [{"connection_name": "Ethernet",
            "interface_name": "x" * 65}, {"connection_name": "Ethernet 2", "interface_name": "y" * 64}]},
            windows=True, disks={"disks": [{"partitions": [{"volumes": [
                {"drive_letter": "C", "label": "z" * 201},
                {"drive_letter": "D", "label": "w" * 200}]}]}]})
        self.assertNotIn("label", payload["interfaces"][0])
        self.assertEqual(payload["interfaces"][1]["label"], "y" * 64)
        self.assertNotIn("description", payload["virtual_disks"][0])
        self.assertEqual(payload["virtual_disks"][1]["description"], "w" * 200)
        self.assertEqual(payload["collection"]["interfaces"]["reason"], "projection_loss")
        self.assertEqual(payload["collection"]["virtual_disks"]["reason"], "projection_loss")


if __name__ == "__main__":
    unittest.main()
