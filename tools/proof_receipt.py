"""Evidence emitted after an engine-specific proof check, not a proof parser.

The candidate digest identifies the declared inputs of one proof owner. It is
not a checkout stamp or evidence that a particular CI invocation ran the owner.
Consumers must supply the independently expected identity and properties.
"""

import hashlib
import json
import re


class ReceiptError(ValueError):
    pass


def require(condition, reason):
    if not condition:
        raise ReceiptError(reason)


def candidate_sha256(identity):
    encoded = json.dumps(identity, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
    return hashlib.sha256(encoded).hexdigest()


def proof_identity(*, owner, engine, sources, features, tools, properties):
    require(isinstance(owner, str) and owner.startswith("//") and bool(engine), "missing proof owner or engine")
    require(sources and all(re.fullmatch(r"[0-9a-f]{64}", digest) for digest in sources.values()),
            "missing or invalid proof source digest")
    require(tools and all(tools.values()), "missing proof tool identity")
    require(properties and all(properties) and len(set(properties)) == len(properties),
            "missing or duplicate proof property")
    return {
        "owner": owner, "engine": engine, "sources": dict(sources), "features": list(features),
        "tools": dict(tools), "properties": list(properties),
    }


def check_receipt(receipt, expected):
    require(isinstance(receipt, dict) and type(receipt.get("schema")) is int and receipt["schema"] == 1,
            "unknown proof receipt schema")
    require(receipt.get("identity") == expected and receipt.get("candidate_sha256") == candidate_sha256(expected),
            f"{expected['owner']}: wrong candidate or proof inputs")
    require(receipt.get("status") == "complete", f"{expected['owner']}: incomplete proof outcome")
    domain, trust, cost = (receipt.get(key) for key in ("domain", "trust", "cost"))
    require(isinstance(domain, str) and domain.strip() and isinstance(trust, list) and trust
            and all(isinstance(item, str) and item.strip() for item in trust),
            f"{expected['owner']}: missing proof domain or trust boundary")
    require(isinstance(cost, dict) and cost
            and all(type(value) is int and value >= 0 for value in cost.values()),
            f"{expected['owner']}: missing or invalid proof cost")


def write_receipt(output, identity, *, domain, trust, cost):
    receipt = {
        "schema": 1, "identity": identity, "candidate_sha256": candidate_sha256(identity),
        "status": "complete", "domain": domain, "trust": list(trust), "cost": cost,
    }
    check_receipt(receipt, identity)
    with (output / "proof_receipt.json").open("x") as stream:
        json.dump(receipt, stream, indent=2, sort_keys=True)
        stream.write("\n")


def check_receipts(receipts, expected):
    pending = {identity["owner"]: identity for identity in expected}
    require(pending and len(pending) == len(expected), "missing or duplicate expected proof owner")
    for receipt in receipts:
        identity = receipt.get("identity") if isinstance(receipt, dict) else None
        owner = identity.get("owner") if isinstance(identity, dict) else None
        require(isinstance(owner, str) and owner in pending, f"unexpected or duplicate proof owner: {owner}")
        check_receipt(receipt, pending.pop(owner))
    require(not pending, f"missing proof receipts: {', '.join(sorted(pending))}")
