import sqlite3
import unittest

from api.models import Parcel, Status
from api.rates import quote, tier_price
from api.serialize import from_wire, to_wire
from api.store import Store
from api.transitions import TransitionError, advance, is_terminal

T1, T2, T3 = "2026-02-01T08:00:00Z", "2026-02-02T09:30:00Z", "2026-02-05T12:00:00Z"
BASE = {"id": "p1", "carrier": "post", "zone": "local", "weightGrams": 1250}


class Returns(unittest.TestCase):
    def test_from_transit(self):
        parcel = advance(advance(Parcel("p1", "post", "local", 1.25), "in_transit", T1), "returned", T3)
        self.assertIs(parcel.status, Status.RETURNED)
        self.assertEqual((parcel.delivered_at, parcel.returned_at), (None, T3))
        for status in ("delivered", "in_transit", "lost", "returned"):
            with self.assertRaises(TransitionError):
                advance(parcel, status, T3)

    def test_from_delivered_keeps_delivered_at(self):
        parcel = Parcel("p1", "post", "local", 1.25)
        for status, at in (("in_transit", T1), ("delivered", T2), ("returned", T3)):
            advance(parcel, status, at)
        self.assertEqual((parcel.status, parcel.delivered_at, parcel.returned_at), (Status.RETURNED, T2, T3))

    def test_not_from_created_or_lost(self):
        with self.assertRaises(TransitionError):
            advance(Parcel("p1", "post", "local", 1.25), "returned", T1)
        with self.assertRaises(TransitionError):
            advance(advance(Parcel("p1", "post", "local", 1.25), "lost", T1), "returned", T2)

    def test_terminal(self):
        self.assertTrue(is_terminal("returned"))
        self.assertTrue(is_terminal("lost"))
        self.assertFalse(is_terminal("delivered"))
        self.assertIsNone(Parcel("p1", "post", "local", 1.25).returned_at)


class Wire(unittest.TestCase):
    def test_round_trip(self):
        parcel = Parcel("p1", "post", "local", 1.25, Status.RETURNED, T2, T3)
        wire = to_wire(parcel)
        self.assertEqual(wire, {**BASE, "status": "returned", "deliveredAt": T2, "returnedAt": T3})
        self.assertEqual(from_wire(wire), parcel)
        direct = from_wire({**BASE, "status": "returned", "returnedAt": T3})
        self.assertEqual((direct.delivered_at, direct.returned_at), (None, T3))
        self.assertNotIn("returnedAt", to_wire(Parcel("p1", "post", "local", 1.25)))

    def test_mismatch(self):
        bad = [
            {**BASE, "status": "returned"},
            {**BASE, "status": "returned", "deliveredAt": T2},
            {**BASE, "status": "delivered", "deliveredAt": T2, "returnedAt": T3},
            {**BASE, "status": "delivered"},
            {**BASE, "status": "created", "returnedAt": T3},
            {**BASE, "status": "in_transit", "deliveredAt": T2},
        ]
        for wire in bad:
            with self.subTest(wire=wire), self.assertRaises(ValueError):
                from_wire(wire)


class Storage(unittest.TestCase):
    def test_store_round_trip(self):
        store = Store()
        parcel = Parcel("p1", "post", "local", 1.25, Status.RETURNED, T2, T3)
        store.save(parcel)
        store.save(Parcel("p2", "swift", "island", 0.5, Status.RETURNED, None, T3))
        self.assertEqual(store.get("p1"), parcel)
        self.assertEqual([p.id for p in store.by_status("returned")], ["p1", "p2"])
        self.assertEqual(store.counts(), {Status.RETURNED: (2, 1750)})
        store.record_event("p1", "returned", T3)
        self.assertEqual(store.events("p1"), [(Status.RETURNED, T3)])

    def test_schema_rules(self):
        db = Store().db
        insert = "INSERT INTO parcels (id, carrier, zone, weight_grams, status, delivered_at, returned_at) VALUES (?, 'post', 'local', 100, ?, ?, ?)"
        good = [("created", None, None), ("delivered", T2, None), ("returned", None, T3), ("returned", T2, T3), ("lost", None, None)]
        for n, row in enumerate(good):
            db.execute(insert, (f"g{n}", *row))
        bad = [
            ("returned", None, None), ("returned", T2, None), ("delivered", T2, T3), ("delivered", None, None),
            ("created", T2, None), ("in_transit", None, T3), ("lost", T2, None), ("teleported", None, None),
        ]
        for n, row in enumerate(bad):
            with self.subTest(row=row), self.assertRaises(sqlite3.IntegrityError):
                db.execute(insert, (f"b{n}", *row))
        with self.assertRaises(sqlite3.IntegrityError):
            db.execute("INSERT INTO parcel_events (parcel_id, status, at) VALUES ('g0', 'teleported', ?)", (T1,))


class Rates(unittest.TestCase):
    def test_limits_are_inclusive(self):
        self.assertEqual([tier_price(w) for w in (1.0, 5.0, 20.0, 31.5)], [420, 790, 1450, 2380])
        self.assertEqual([tier_price(w) for w in (1.001, 5.001, 20.001, 31.6)], [790, 1450, 2380, 2475])
        self.assertEqual(quote(Parcel("p1", "post", "local", 5.0)), 841)
