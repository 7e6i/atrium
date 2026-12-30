"""Bandwidth rate parsing/formatting shared by device and hub."""

from __future__ import annotations

import re


def parse_rate_mbps(value) -> float:
    """Parse an Incus NIC rate string (e.g. '10Mbit') into Mbps."""
    if value is None:
        return 0.0
    text = str(value).strip().lower()
    if not text or text in ("0", "none", "unlimited"):
        return 0.0
    match = re.match(r"^([0-9]+(?:\.[0-9]+)?)\s*([kmg]?)(?:i?bit|bps)?$", text)
    if not match:
        return 0.0
    number = float(match.group(1))
    unit = match.group(2)
    multiplier = {"": 0.000001, "k": 0.001, "m": 1.0, "g": 1000.0}.get(unit, 1.0)
    return number * multiplier


def format_rate_mbps(value: float) -> str:
    return f"{float(value):g}Mbit"


def parse_limit_value(value, label: str = "Bandwidth limit") -> float:
    """Validate a user-provided limit value in Mbps (blank/0 = no limit)."""
    if value is None or value == "":
        return 0.0
    try:
        number = float(value)
    except (TypeError, ValueError) as exc:
        raise ValueError(f"{label} must be a number in Mbps.") from exc
    if number != number or number in (float("inf"), float("-inf")):
        raise ValueError(f"{label} must be a finite number.")
    if number < 0 or number > 100000:
        raise ValueError(f"{label} must be between 0 and 100000 Mbps.")
    return number
