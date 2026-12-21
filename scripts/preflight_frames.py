"""Load and validate bounded frame fixtures for script preflight."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

MAX_BYTES = 1_048_576
MAX_CHANNELS = 8
MAX_FRAMES = 4096
LENGTHS = (*range(9), 12, 16, 20, 24, 32, 48, 64)


def _unique_fields(pairs):
    fields = {}
    for key, value in pairs:
        if key in fields:
            raise ValueError(f"duplicate fixture field: {key}")
        fields[key] = value
    return fields


def load_fixture(path: Path) -> tuple[tuple[str, ...], list[dict[str, Any]]]:
    """Load a JSON fixture and return channel names and worker-shaped frames.

    DBC paths are resolved relative to the fixture file. DBC decoding is an
    optional feature and is required only when at least one DBC is configured.
    """
    path = Path(path)
    if path.stat().st_size > MAX_BYTES:
        raise ValueError("fixture exceeds size limit")
    try:
        obj = json.loads(
            path.read_text(encoding="utf-8"), object_pairs_hook=_unique_fields
        )
    except (OSError, UnicodeError, json.JSONDecodeError) as exc:
        raise ValueError(f"cannot read fixture: {exc}") from exc
    if not isinstance(obj, dict) or set(obj) != {"channels", "frames"}:
        raise ValueError("fixture must contain exactly channels and frames")
    channels, source_frames = obj["channels"], obj["frames"]
    if not isinstance(channels, dict) or not 1 <= len(channels) <= MAX_CHANNELS:
        raise ValueError("channels must be an object with 1 to 8 entries")
    if any(
        not isinstance(k, str)
        or not k
        or len(k.encode("utf-8")) > 128
        or (v is not None and not isinstance(v, str))
        for k, v in channels.items()
    ):
        raise ValueError("invalid channel name or DBC path")
    if not isinstance(source_frames, list) or len(source_frames) > MAX_FRAMES:
        raise ValueError("frames must be a bounded array")

    catalogs: dict[str, Any] = {}
    if any(value is not None for value in channels.values()):
        try:
            import cantools
        except ImportError as exc:
            raise ValueError("cantools is required for configured DBC files") from exc
        for name, dbc_path in channels.items():
            if dbc_path is not None:
                full = (path.parent / dbc_path).resolve()
                if full.stat().st_size > 16 * MAX_BYTES:
                    raise ValueError(f"DBC too large: {full}")
                catalogs[name] = cantools.database.load_file(
                    str(full), database_format="dbc"
                )

    frames: list[dict[str, Any]] = []
    decoded_count = 0
    for i, frame in enumerate(source_frames):
        if (
            not isinstance(frame, dict)
            or not {"channel", "can_id", "data"} <= frame.keys()
            or frame.keys() - {"channel", "can_id", "data", "extended", "direction"}
        ):
            raise ValueError(f"invalid frame fields at index {i}")
        channel, can_id, data = frame["channel"], frame["can_id"], frame["data"]
        extended = frame.get("extended", False)
        direction = frame.get("direction", "rx")
        if not isinstance(channel, str) or channel not in channels:
            raise ValueError(f"unknown channel at frame {i}")
        if type(can_id) is not int or not 0 <= can_id <= (
            0x1FFFFFFF if extended else 0x7FF
        ):
            raise ValueError(f"invalid CAN ID at frame {i}")
        if (
            type(extended) is not bool
            or not isinstance(data, list)
            or len(data) not in LENGTHS
            or any(type(b) is not int or not 0 <= b <= 255 for b in data)
        ):
            raise ValueError(f"invalid frame payload at index {i}")
        if direction not in ("rx", "tx"):
            raise ValueError(f"invalid direction at frame {i}")
        number = tuple(channels).index(channel) + 1
        result: dict[str, Any] = {
            "channel": number,
            "logical_channel": channel,
            "can_id": can_id,
            "data": data,
            "source": number,
            "sequence": i,
            "signals": [],
            "signals_omitted": 0,
            "fd": len(data) > 8,
            "dlc": LENGTHS.index(len(data)),
            "remote": False,
            "brs": False,
            "esi": False,
            "timestamp_ns": i * 1000000,
            "extended": extended,
            "direction": direction,
        }
        catalog = catalogs.get(channel)
        if catalog is not None:
            try:
                message = catalog.get_message_by_frame_id(
                    can_id, force_extended_id=extended
                )
            except KeyError as exc:
                raise ValueError(
                    f"unknown DBC frame ID on channel {channel}: {can_id}"
                ) from exc
            if message.is_extended_frame != extended or message.length != len(data):
                raise ValueError(
                    f"DBC identifier or payload length mismatch at frame {i}"
                )
            result["fd"] = message.is_fd or len(data) > 8
            decoded = message.decode(bytes(data), decode_choices=False)
            raw_values = message.decode(
                bytes(data), decode_choices=False, scaling=False
            )
            decoded_count += len(decoded)
            if decoded_count > 65536:
                raise ValueError("fixture exceeds 65536 decoded signal values")
            for signal in message.signals:
                if signal.name not in decoded:
                    continue  # inactive multiplexed branch
                raw = raw_values[signal.name]
                label = (signal.choices or {}).get(raw)
                result["signals"].append(
                    {
                        "message": message.name,
                        "name": signal.name,
                        "unit": signal.unit or "",
                        "raw_kind": (
                            "float"
                            if signal.is_float
                            else "signed" if signal.is_signed else "unsigned"
                        ),
                        "raw": raw,
                        "physical": decoded[signal.name],
                        "dbc_source": number,
                        "label": None if label is None else str(label),
                    }
                )
        frames.append(result)
    return tuple(channels), frames
