"""Shape and behavior checks for mixed-carrier DATA_V1 receipts."""


def require(condition, message):
    if not condition:
        raise ValueError(message)


def inspect_data_receipts(evidence):
    require(evidence["version"] == 1, "unexpected DATA_V1 receipt format")
    cases = {case["delivery"]: case for case in evidence["cases"]}
    require(len(evidence["cases"]) == 3 and set(cases) == {"Latest", "Reliable", "Unreliable"},
            "DATA_V1 needs one mixed-carrier receipt per delivery mode")
    for case in cases.values():
        require(bytes(case["quic_to_sctp"]) == b"QUIC to SCTP"
                and bytes(case["sctp_to_quic"]) == b"SCTP to QUIC", "DATA_V1 peer payload differs")
    repaired = {"unit_seq": 0, "repaired": True}
    unrepaired = {"unit_seq": 0, "repaired": False}
    require((cases["Reliable"]["publisher_loss"], cases["Reliable"]["subscriber_loss"]) == (repaired, repaired)
            and (cases["Unreliable"]["publisher_loss"], cases["Unreliable"]["subscriber_loss"]) == (unrepaired, None)
            and (cases["Latest"]["publisher_loss"], cases["Latest"]["subscriber_loss"]) == (None, None),
            "DATA_V1 loss observations differ from the mixed-carrier fault cases")
