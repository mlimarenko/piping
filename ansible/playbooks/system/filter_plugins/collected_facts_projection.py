"""Normalize untrusted setup and win_disk_info child observations."""

from ipaddress import ip_interface
from collections.abc import Mapping
import re


def _name(value):
    return (isinstance(value, str) and bool(value.strip()) and value == value.strip()
            and len(value) <= 64 and all(ord(char) >= 32 and ord(char) != 127 for char in value))


def _sequence(value):
    return isinstance(value, list)


def _size(row, source, key, reasons):
    if key not in source:
        return
    value = source[key]
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        reasons.append("invalid_record")
        return
    size = value // 1048576
    if 0 < size <= 2147483647:
        row["size_mb"] = size
    else:
        reasons.append("invalid_record")


def _addresses(fact, windows, reasons):
    result = []
    for key in (("ipv4", "ipv6") if windows else ("ipv4", "ipv4_secondaries", "ipv6")):
        if key not in fact:
            continue
        raw = fact[key]
        entries = [raw] if isinstance(raw, Mapping) else raw
        if not _sequence(entries):
            reasons.append("invalid_record")
            continue
        for entry in entries:
            if not isinstance(entry, Mapping):
                reasons.append("invalid_record")
                continue
            address, prefix = entry.get("address"), entry.get("prefix")
            if isinstance(prefix, str) and re.fullmatch(r"[0-9]{1,3}", prefix):
                prefix = int(prefix)
            if not isinstance(address, str) or "%" in address or isinstance(prefix, bool) or not isinstance(prefix, int):
                reasons.append("invalid_record")
                continue
            try:
                parsed = ip_interface(f"{address}/{prefix}")
                if (key.startswith("ipv4") and parsed.version != 4) or (key == "ipv6" and parsed.version != 6):
                    raise ValueError("wrong address family")
                cidr = str(parsed)
            except ValueError:
                reasons.append("invalid_record")
                continue
            if cidr not in result:
                result.append(cidr)
    return result


def project_children(facts, windows, disk_info):
    network, disks = [], []
    interfaces, witnesses, volumes = [], [], []
    names = set()
    entries = facts.get("interfaces")
    if not _sequence(entries):
        network.append("provider_unavailable")
        entries = []
    interface_names = [((entry.get("connection_name") or entry.get("interface_name"))
                        if windows and isinstance(entry, Mapping) else entry)
                       for entry in entries]
    duplicate_names = {name for name in interface_names if _name(name) and interface_names.count(name) > 1}
    for entry in entries:
        if windows:
            if not isinstance(entry, Mapping):
                network.append("invalid_record")
                continue
            name = entry.get("connection_name") or entry.get("interface_name")
            fact = entry
        else:
            name = entry
            if name == "lo":
                network.append("projection_loss")
                continue
            if not _name(name):
                network.append("invalid_record")
                continue
            fact = facts.get(name.replace("-", "_"))
            if not isinstance(fact, Mapping) or fact.get("device") != name:
                network.append("ambiguous_record")
                continue
        if not _name(name):
            network.append("invalid_record")
            continue
        row = {"name": name}
        label = fact.get("interface_name") if windows else fact.get("device")
        if isinstance(label, str) and label:
            if len(label) <= 64:
                row["label"] = label
            else:
                network.append("projection_loss")
        elif label is not None and not isinstance(label, str):
            network.append("invalid_record")
        active = fact.get("active")
        if active is not None and not windows:
            if isinstance(active, bool):
                row["enabled"] = active
            else:
                network.append("invalid_record")
        mtu = fact.get("mtu")
        if mtu is not None:
            if isinstance(mtu, int) and not isinstance(mtu, bool) and 0 < mtu <= 2147483647:
                row["mtu"] = mtu
            else:
                network.append("invalid_record")
        mac = fact.get("macaddress")
        if mac is not None and mac != "":
            if isinstance(mac, str) and re.fullmatch(r"[0-9a-fA-F]{2}(?::[0-9a-fA-F]{2}){5}", mac):
                row["mac"] = mac
            else:
                network.append("invalid_record")
        addresses = _addresses(fact, windows, network)
        if addresses:
            row["addresses"] = addresses
        witnesses.append(row)
        if name in duplicate_names or name in names:
            network.append("ambiguous_record")
        else:
            names.add(name)
            interfaces.append(row)
    mac_counts = {}
    prefixes = {}
    for row in witnesses:
        if "mac" in row:
            mac = row["mac"].lower()
            mac_counts[mac] = mac_counts.get(mac, 0) + 1
        for cidr in row.get("addresses", []):
            host = ip_interface(cidr).ip
            prefixes.setdefault(host, set()).add(cidr)
    conflicting_hosts = {host for host, cidrs in prefixes.items() if len(cidrs) > 1}
    for row in interfaces:
        if "mac" in row and mac_counts[row["mac"].lower()] > 1:
            del row["mac"]
            network.append("ambiguous_record")
        if "addresses" in row:
            retained = [cidr for cidr in row["addresses"] if ip_interface(cidr).ip not in conflicting_hosts]
            if len(retained) != len(row["addresses"]):
                network.append("ambiguous_record")
            if retained:
                row["addresses"] = retained
            else:
                del row["addresses"]
    if windows:
        entries = disk_info.get("disks") if isinstance(disk_info, Mapping) else None
        if isinstance(disk_info, Mapping) and disk_info.get("failed"):
            disks.append("provider_unavailable")
        if not _sequence(entries):
            disks.append("provider_unavailable")
            entries = []
        for disk in entries:
            parts = disk.get("partitions") if isinstance(disk, Mapping) else None
            if not _sequence(parts):
                disks.append("invalid_record")
                continue
            for part in parts:
                items = part.get("volumes") if isinstance(part, Mapping) else None
                if not _sequence(items):
                    disks.append("invalid_record")
                    continue
                for volume in items:
                    if isinstance(volume, Mapping):
                        volumes.append(volume)
                    else:
                        disks.append("invalid_record")
        candidates = volumes
    else:
        candidates = facts.get("mounts")
        if not _sequence(candidates):
            disks.append("provider_unavailable")
            candidates = []
    candidate_names = []
    candidate_devices = []
    for item in candidates:
        if not isinstance(item, Mapping):
            continue
        if windows:
            letter = item.get("drive_letter")
            name = f"{letter}:" if isinstance(letter, str) and re.fullmatch(r"[A-Za-z]", letter) else item.get("path")
        else:
            name = item.get("mount")
            device = item.get("device")
            if isinstance(device, str) and device.startswith("/dev/"):
                candidate_devices.append(device)
        if _name(name):
            candidate_names.append(name)
    duplicate_names = {name for name in candidate_names if candidate_names.count(name) > 1}
    duplicate_devices = {device for device in candidate_devices if candidate_devices.count(device) > 1}
    rows, names = [], set()
    for item in candidates:
        if not isinstance(item, Mapping):
            disks.append("invalid_record")
            continue
        if windows:
            letter = item.get("drive_letter")
            if letter is not None and letter != "" and (not isinstance(letter, str) or not re.fullmatch(r"[A-Za-z]", letter)):
                disks.append("invalid_record")
                continue
            name = f"{letter}:" if letter else item.get("path")
            description = item.get("label") or item.get("type")
            size_key = "size"
        else:
            device = item.get("device")
            if not isinstance(device, str) or not device:
                disks.append("invalid_record")
                continue
            if not device.startswith("/dev/"):
                disks.append("projection_loss")
                continue
            if device in duplicate_devices:
                disks.append("ambiguous_record")
                continue
            name = item.get("mount")
            description, size_key = device, "size_total"
        if not _name(name):
            disks.append("invalid_record")
            continue
        if name in duplicate_names:
            disks.append("ambiguous_record")
            continue
        if name in names:
            disks.append("ambiguous_record")
            continue
        names.add(name)
        row = {"name": name}
        if isinstance(description, str) and description:
            if len(description) <= 200:
                row["description"] = description
            else:
                disks.append("projection_loss")
        elif description is not None and not isinstance(description, str):
            disks.append("invalid_record")
        _size(row, item, size_key, disks)
        rows.append(row)
    # The aggregate uses all provider evidence, independently of writable children.
    sizes = {}
    aggregate_known = True
    aggregate_items = entries if windows else candidates
    for index, item in enumerate(aggregate_items):
        if not isinstance(item, Mapping):
            aggregate_known = False
            continue
        device = index if windows else item.get("device")
        size = item.get("size" if windows else "size_total")
        if (not windows and (not isinstance(device, str) or not device.startswith("/dev/"))
                or isinstance(size, bool) or not isinstance(size, int) or size <= 0):
            aggregate_known = False
            continue
        if device in sizes and sizes[device] != size:
            aggregate_known = False
        sizes[device] = size
    if windows and isinstance(disk_info, Mapping) and disk_info.get("failed"):
        aggregate_known = False
    total_mb = sum(sizes.values()) // 1048576 if aggregate_known else 0
    result = {"network": network, "disks": disks,
              "interfaces": interfaces, "virtual_disks": rows}
    if 0 < total_mb <= 2147483647:
        result["disk_total_mb"] = total_mb
    return result


class FilterModule:
    def filters(self):
        return {"piping_project_children": project_children}
