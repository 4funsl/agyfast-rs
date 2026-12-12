import assert from "node:assert/strict";
import test from "node:test";

process.env.TZ = "Pacific/Auckland";

const { formatDate } = await import("../src/format.js");
const { BADGES, ORDER, STATUS_LABELS, badge, label } = await import("../src/status.js");
const { filterCounts, row, sortByStatus } = await import("../src/table.js");

test("returned is presented", () => {
  assert.deepEqual(ORDER, ["created", "in_transit", "delivered", "returned", "lost"]);
  assert.equal(label("returned"), "Returned to sender");
  assert.equal(badge("returned"), "badge-warn");
  assert.equal(STATUS_LABELS.returned, "Returned to sender");
  assert.equal(BADGES.returned, "badge-warn");
});

test("row prefers returnedAt", () => {
  const delivered = "2026-03-01T02:30:00Z";
  const returned = "2026-03-09T23:45:00Z";
  assert.deepEqual(row({ id: "p1", status: "returned", deliveredAt: delivered, returnedAt: returned }), [
    "p1", "Returned to sender", "badge-warn", "2026-03-09 23:45 UTC",
  ]);
  assert.deepEqual(row({ id: "p2", status: "delivered", deliveredAt: delivered }), [
    "p2", "Delivered", "badge-ok", "2026-03-01 02:30 UTC",
  ]);
  assert.equal(row({ id: "p3", status: "returned", returnedAt: returned })[3], "2026-03-09 23:45 UTC");
  assert.equal(row({ id: "p4", status: "created" })[3], "—");
});

test("order and counts include returned", () => {
  const parcels = [{ id: "a", status: "lost" }, { id: "b", status: "returned" }, { id: "c", status: "delivered" }];
  assert.deepEqual(sortByStatus(parcels).map((parcel) => parcel.id), ["c", "b", "a"]);
  assert.deepEqual(filterCounts(parcels), [["created", 0], ["in_transit", 0], ["delivered", 1], ["returned", 1], ["lost", 1]]);
});

test("formatDate is UTC east of Greenwich too", () => {
  assert.equal(formatDate("2026-06-30T23:59:00Z"), "2026-06-30 23:59 UTC");
});
