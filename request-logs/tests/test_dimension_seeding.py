"""Tests for constant-CSV dimension seeding (grow=False reproducibility).

The load path is the only part with real logic: CSV strings must round-trip
back to the dataclasses with correct types (bool, int, str|None->None). These
tests write a tiny CSV set to a tmp dir and assert the loaded pools match.
"""

import csv
import os
from dataclasses import asdict, fields

import pytest

from src.dimensions import DimensionManager, DimHost, DimEndpoint, DimClient, DimDate


def _write_csv(path, dc_cls, records):
    fieldnames = [f.name for f in fields(dc_cls)]
    with open(path, "w", newline="", encoding="utf-8") as fh:
        w = csv.DictWriter(fh, fieldnames=fieldnames)
        w.writeheader()
        for r in records:
            # mimic how export writes dataclasses: str() of each value, None->""
            w.writerow({k: ("" if v is None else v) for k, v in asdict(r).items()})


@pytest.fixture
def seed_dir(tmp_path):
    """A minimal but type-complete seed set generated from a fresh manager."""
    gen = DimensionManager(seed=42, grow=True)
    for _ in range(3):
        gen.create_host()
    for _ in range(4):
        gen.create_endpoint()
    for _ in range(5):
        gen.create_client()
    gen.get_or_create_date(__import__("datetime").datetime(2026, 10, 6))

    _write_csv(tmp_path / "dim_host.csv", DimHost, gen.hosts)
    _write_csv(tmp_path / "dim_endpoint.csv", DimEndpoint, gen.endpoints)
    _write_csv(tmp_path / "dim_client.csv", DimClient, gen.clients)
    _write_csv(tmp_path / "dim_date.csv", DimDate, list(gen.dates.values()))
    return str(tmp_path), gen


def test_grow_false_loads_from_csv(seed_dir):
    sdir, gen = seed_dir
    m = DimensionManager(grow=False)
    m.initialize_pool(hosts=999, endpoints=999, clients=999, seed_dir=sdir)

    # Loaded exactly the seeded counts, NOT the random 999 pool.
    assert len(m.hosts) == 3
    assert len(m.endpoints) == 4
    assert len(m.clients) == 5
    assert len(m.dates) == 1


def test_loaded_values_round_trip_with_types(seed_dir):
    sdir, gen = seed_dir
    m = DimensionManager(grow=False)
    m.initialize_pool(seed_dir=sdir)

    # Keys are stable (reusable from test clients) and types are coerced back.
    assert m.hosts[0].host_key == gen.hosts[0].host_key
    assert isinstance(m.hosts[0].is_current, bool)
    assert isinstance(m.endpoints[0].is_authenticated, bool)
    assert isinstance(m.clients[0].is_bot, bool)

    # Optional str|None fields: empty CSV cell -> None, non-empty -> str.
    for c in m.clients:
        assert c.api_client_id is None or isinstance(c.api_client_id, str)
    for h in m.hosts:
        assert h.expiration_date is None  # all generated hosts have None here


def test_reproducible_across_two_loads(seed_dir):
    sdir, _ = seed_dir
    a = DimensionManager(grow=False)
    a.initialize_pool(seed_dir=sdir)
    b = DimensionManager(grow=False)
    b.initialize_pool(seed_dir=sdir)

    assert [asdict(h) for h in a.hosts] == [asdict(h) for h in b.hosts]
    assert [asdict(e) for e in a.endpoints] == [asdict(e) for e in b.endpoints]
    assert [asdict(c) for c in a.clients] == [asdict(c) for c in b.clients]


def test_grow_true_ignores_seed_and_generates(seed_dir):
    sdir, _ = seed_dir
    m = DimensionManager(grow=True)
    m.initialize_pool(hosts=7, endpoints=8, clients=9, seed_dir=sdir)
    # grow=True must generate the random pool, not load the 3/4/5 seed.
    assert len(m.hosts) == 7
    assert len(m.endpoints) == 8
    assert len(m.clients) == 9


def test_missing_csv_falls_back_to_generation(tmp_path):
    m = DimensionManager(grow=False)
    m.initialize_pool(hosts=2, endpoints=3, clients=4, seed_dir=str(tmp_path))
    # No CSVs present -> generate the requested pool.
    assert len(m.hosts) == 2
    assert len(m.endpoints) == 3
    assert len(m.clients) == 4
