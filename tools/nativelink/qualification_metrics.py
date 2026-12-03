"""Schedule, thresholds and Bazel RPC parsing for manual NativeLink qualification."""

from collections import Counter, defaultdict
import math
import re
from statistics import median


SMALL = "//tools/nativelink:resources_test"
CLOCK = "//crates/pulsebeam-clock:unit_tests"
WEBRTC = "//crates/pulsebeam-libwebrtc-sys:unit_tests"


def schedule():
    families = [
        ("warm-small", 6, (SMALL,)), ("warm-clock", 6, (CLOCK,)), ("warm-webrtc", 6, (WEBRTC,)),
        ("cold-clock-wave", 4, (CLOCK, CLOCK)), ("edit-webrtc-wave", 4, (WEBRTC, WEBRTC)),
        ("edit-mixed-wave", 4, (CLOCK, WEBRTC)), ("cold-clock", 3, (CLOCK,)),
        ("cold-webrtc", 1, (WEBRTC,)), ("llvm", 2, (CLOCK,)),
    ]
    for family, size, targets in families:
        variants = ("native", "stock") if family == "llvm" else ("local", "native")
        for i in range(size):
            yield family, i, variants if i % 2 == 0 else variants[::-1], targets


def positive(value):
    return type(value) in (int, float) and math.isfinite(value) and value > 0


def nonnegative_int(value):
    return type(value) is int and value >= 0


def p90(values):
    return sorted(values)[math.ceil(0.9 * len(values)) - 1]


def summary(values):
    return {"median": median(values), "p90": p90(values), "max": max(values)}


def parity(left, right):
    return all(a["testcases"] and a["testcases"] == b["testcases"]
               and a["log_materialized"] and b["log_materialized"]
               for a, b in zip(left["clients"], right["clients"], strict=True))


def accepted(sample, targets):
    return (not sample.get("not_run") and not sample.get("error") and positive(sample.get("wall_seconds"))
            and (sample["mode"] == "local" or sample.get("authenticated") is True)
            and [client["target"] for client in sample.get("clients", [])] == list(targets)
            and all(client.get("returncode") == 0 and positive(client.get("wall_seconds"))
                    and client.get("xml_materialized") for client in sample["clients"]))


def benchmark_gate(samples):
    results = {}
    faults = []
    llvm_faults = []
    for family, i, variants, targets in schedule():
        rows = [samples[f"{family}-{i:02d}-{variant}"] for variant in variants]
        messages = llvm_faults if family == "llvm" else faults
        if not all(accepted(row, targets) for row in rows):
            for row in rows:
                if not accepted(row, targets):
                    messages.append(f"{row['id']}: {row.get('not_run') or row.get('error') or 'client failure or incomplete auth/artifact evidence'}")
            continue
        if not parity(*rows):
            messages.append(f"{family}-{i:02d}: test artifact mismatch")
            continue
        results.setdefault(family, []).append(dict(zip(variants, rows, strict=True)))

    result = {}
    for family, pairs in results.items():
        if family == "llvm":
            timings = {mode: summary([pair[mode]["wall_seconds"] for pair in pairs]) for mode in ("native", "stock")}
            if len(pairs) == 2:
                for field in ("bytestream_upload_bytes", "logical_tier_bytes", "worker_starts"):
                    counts = {mode: [p[mode].get("telemetry", {}).get(field) for p in pairs] for mode in timings}
                    if not all(nonnegative_int(n) for ns in counts.values() for n in ns):
                        llvm_faults.append(f"llvm: missing {field}")
                    elif field == "worker_starts" and any(a > b for a, b in zip(counts["native"], counts["stock"], strict=True)):
                        llvm_faults.append("llvm: projected toolchain increased worker starts")
                    elif field != "worker_starts" and (not sum(counts["stock"]) or 10 * sum(counts["native"]) > 3 * sum(counts["stock"])):
                        llvm_faults.append(f"llvm: less than 70% reduction in {field}")
                if timings["native"]["median"] >= timings["stock"]["median"]:
                    llvm_faults.append("llvm: no median wall-time improvement")
            result[family] = timings
            continue
        local, native = ([p[mode]["wall_seconds"] for p in pairs] for mode in ("local", "native"))
        local_clients, native_clients = ([c["wall_seconds"] for p in pairs for c in p[mode]["clients"]] for mode in ("local", "native"))
        result[family] = {"wave": {"local": summary(local), "native": summary(native)},
                          "client": {"local": summary(local_clients), "native": summary(native_clients)}}
        if family == "cold-webrtc":
            if native[0] > 1.15 * local[0]: faults.append(f"{family}: cold NativeLink latency exceeded 115% of local")
        elif family == "edit-mixed-wave":
            if any(stat(native) > 1.10 * stat(local) for stat in (median, p90)):
                faults.append(f"{family}: mixed wave regressed by more than 10%")
        elif family.endswith("-wave"):
            if median(native) > .90 * median(local) or sum(a < b for a, b in zip(native, local, strict=True)) < 3:
                faults.append(f"{family}: NativeLink did not lower wave median by 10% with 3 paired wins")
            if p90(native_clients) > 1.10 * p90(local_clients):
                faults.append(f"{family}: NativeLink client p90 exceeded 110% of local")
        else:
            for stat, pct, floor in ((median, .10, .5), (p90, .15, 1)):
                if stat(native) - stat(local) > max(pct * stat(local), floor):
                    faults.append(f"{family}: excessive {stat.__name__} overhead")

    local_work = native_work = joined = 0
    for family in ("cold-clock-wave", "edit-webrtc-wave", "edit-mixed-wave"):
        for pair in results.get(family, []):
            local = pair["local"].get("telemetry", {})
            native = pair["native"].get("telemetry", {})
            values = (local.get("cacheable_starts"), native.get("cacheable_starts"), native.get("joined_worker_operations"))
            if not all(nonnegative_int(x) for x in values) or native.get("within_reservations") is not True:
                faults.append(f"{pair['native']['id']}: incomplete work or scheduler admission evidence")
            else:
                local_work += values[0]
                native_work += values[1]
                joined += values[2]
    if not (local_work > 0 and joined > 0 and 5 * native_work <= 4 * local_work):
        faults.append("overlapping waves did not prove 20% fewer cacheable starts with joined worker operations")
    return {"qualified": not faults and not llvm_faults, "rollout_reasons": faults,
            "llvm_improved": not llvm_faults, "llvm_reasons": llvm_faults, "statistics": result}


BLOB = re.compile(rb"(?:^|/)(?:blobs|compressed-blobs/[^/]+)/([a-f0-9]{64})/(\d+)(?:$|/)")


def varint(data, i):
    result = 0
    for shift in range(0, 70, 7):
        if i == len(data):
            raise ValueError("truncated varint")
        n = data[i]
        i += 1
        result |= (n & 127) << shift
        if n < 128:
            return result, i
    raise ValueError("overlong varint")


def message(data):
    fields = defaultdict(list)
    i = 0
    while i < len(data):
        key, i = varint(data, i)
        wire = key & 7
        if wire == 0:
            item, i = varint(data, i)
        elif wire == 2:
            size, i = varint(data, i)
            if size > len(data) - i:
                raise ValueError("truncated protobuf field")
            item = data[i:i + size]
            i += size
        else:
            raise ValueError(f"unsupported wire type {wire}")
        fields[key >> 3].append(item)
    return fields


def field(fields, key, default=b""):
    values = fields.get(key)
    if not values:
        return default
    if len(values) != 1:
        raise ValueError(f"repeated singular field {key}")
    return values[0]


def timestamp(entry, key):
    stamp = message(field(entry, key))
    return 10**9 * field(stamp, 1, 0) + field(stamp, 2, 0)


def entries(path):
    with path.open("rb") as stream:
        while first := stream.read(1):
            length_bytes = bytearray(first)
            while length_bytes[-1] & 128 and len(length_bytes) < 10:
                more = stream.read(1)
                if not more:
                    raise ValueError("truncated RPC entry length")
                length_bytes.extend(more)
            size, _ = varint(length_bytes, 0)
            data = stream.read(size)
            if len(data) != size:
                raise ValueError("truncated RPC entry")
            yield message(data)


def capture(path):
    methods = Counter()
    uploads = Counter()
    downloads = 0
    executed = defaultdict(list)
    for entry in entries(path):
        method = field(entry, 3).decode("ascii").rsplit("/", 1)[-1]
        methods[method] += 1
        if method not in {"Read", "Write", "Execute"}:
            continue
        details = message(field(entry, 4))
        if method == "Read":
            downloads += field(message(field(details, 5)), 3, 0)
        elif method == "Write":
            call = message(field(details, 6))
            count = field(call, 3, 0)
            digests = {match.groups() for name in call.get(1, ()) if (match := BLOB.search(name))}
            if len(digests) == 1:
                [digest] = digests
                uploads[b"/".join(digest).decode("ascii")] += count
            elif count:
                raise ValueError("could not identify one digest for a ByteStream Write RPC")
        else:
            [payload] = details.values()
            call = message(payload[0])
            request = message(field(call, 1))
            digest = message(field(request, 6))
            hash_hex = field(digest, 1).decode("ascii")
            if not re.fullmatch(r"[a-f0-9]{64}", hash_hex):
                raise ValueError("unexpected execution digest")
            action = f"{hash_hex}/{field(digest, 2, 0)}"
            operations = set()
            cached = completed = False
            for response in call.get(2, []):
                operation = message(response)
                metadata = message(field(operation, 2))
                if field(metadata, 1).endswith(b"ExecuteOperationMetadata") and field(message(field(metadata, 2)), 1, 0) == 3:
                    operations.add(field(operation, 1).decode())
                result = message(field(operation, 5))
                if field(result, 1).endswith(b"ExecuteResponse"):
                    execution = message(field(result, 2))
                    cached |= bool(field(execution, 2, 0))
                    status = message(field(execution, 3))
                    outcome = message(field(execution, 1))
                    completed |= (bool(field(operation, 3, 0)) and 1 in execution
                                  and field(status, 1, 0) == 0 and field(outcome, 4, 0) == 0)
            executed[action].append({"start_ns": timestamp(entry, 5), "end_ns": timestamp(entry, 6),
                                     "executing": sorted(operations), "cached": cached, "completed": completed,
                                     "skip_cache": bool(field(request, 3, 0))})
    return {"methods": dict(methods), "downloads": downloads, "uploads": dict(uploads), "execute": dict(executed)}


def overlapping_operations(left, right):
    common = set()
    for digest in left.keys() & right.keys():
        for a in left[digest]:
            for b in right[digest]:
                if a["skip_cache"] or b["skip_cache"]:
                    continue
                if max(a["start_ns"], b["start_ns"]) < min(a["end_ns"], b["end_ns"]):
                    common.update(set(a["executing"]) & set(b["executing"]))
    return common
