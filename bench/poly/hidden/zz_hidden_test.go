package agent

import (
	"reflect"
	"testing"
)

func TestHiddenReturned(t *testing.T) {
	status, err := ParseStatus("returned")
	if err != nil || status != Returned || Returned.String() != "returned" {
		t.Fatalf("ParseStatus = %v, %v; String = %q", status, err, Returned.String())
	}
	if want := []Status{Created, InTransit, Delivered, Returned, Lost}; !reflect.DeepEqual(Lifecycle, want) {
		t.Fatalf("Lifecycle = %v", Lifecycle)
	}
	seen := map[Status]bool{}
	for _, status := range Lifecycle {
		seen[status] = true
	}
	if len(seen) != 5 {
		t.Fatalf("statuses are not distinct: %v", Lifecycle)
	}
	record, err := ParseLine("p9\treturned\t750")
	if err != nil || record != (Record{ID: "p9", Status: Returned, Grams: 750}) {
		t.Fatalf("ParseLine = %+v, %v", record, err)
	}
}

func TestHiddenSummary(t *testing.T) {
	records := []Record{
		{ID: "a", Status: Lost, Grams: 100},
		{ID: "b", Status: Returned, Grams: 300},
		{ID: "c", Status: Created, Grams: 20},
		{ID: "d", Status: Returned, Grams: 50},
		{ID: "e", Status: Delivered, Grams: 7},
	}
	want := "created\t1\t20\ndelivered\t1\t7\nreturned\t2\t350\nlost\t1\t100\n"
	for run := 0; run < 50; run++ {
		if got := Summarize(records); got != want {
			t.Fatalf("run %d: Summarize = %q, want %q", run, got, want)
		}
	}
}
