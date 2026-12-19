import bisect
import csv
import json
import math
import statistics
import sys
from datetime import datetime


def seconds(value):
    return datetime.fromisoformat(value).timestamp() if value else None


def observations(lines):
    prior = None
    for line in lines:
        row = json.loads(line)
        if "sample" not in row:
            yield row
            continue
        sample = row["sample"]
        tick = sample["tick"]
        if sample["stream_seq"] != tick["id"]:
            continue
        prediction = None
        if prior and prior["forecast"] and tick["earliest"]:
            issued = seconds(prior["issued_at"])
            if issued < min(seconds(prior["forecast"]), seconds(tick["earliest"])):
                prediction = prior["forecast"]
        yield dict(best_at=tick["best"], earliest_at=tick["earliest"], latest_at=tick["latest"],
                   measured_at=sample["measured"], predicted_at=prediction,
                   period_us=tick["period_us"], continuity=tick["continuity"])
        prior = row


def forecasts(rows):
    errors = []
    inside = 0
    for tick in rows:
        prediction = seconds(tick["predicted_at"])
        lower = seconds(tick["earliest_at"])
        if prediction is None or lower is None or tick["continuity"] not in ("continuous", "phase_break"):
            continue
        errors.append(abs(prediction - seconds(tick["measured_at"])))
        inside += lower <= prediction <= seconds(tick["latest_at"])
    periods = [tick["period_us"] / 1e6 for tick in rows if tick["period_us"]]
    return dict(ticks=len(rows), period_s=statistics.median(periods) if periods else None,
                scored=len(errors), inside=inside, mae_s=statistics.mean(errors) if errors else None,
                p95_s=sorted(errors)[math.ceil(len(errors)*0.95)-1] if errors else None)


def tower_check(rows, readings):
    times = [seconds(tick["best_at"]) for tick in rows]
    previous = {}
    pairs = covered = crossed = changed = aligned = possible = controls = observed_changes = 0
    for territory, at, ehp, dps in readings:
        end = seconds(at)
        old = previous.get(territory)
        previous[territory] = end, ehp, dps
        if not old:
            continue
        start, previous_ehp, previous_dps = old
        if end < start:
            raise ValueError("Tower readings must be ordered by observation time per territory")
        if not (0 < end - start <= 8) or ehp != previous_ehp:
            continue
        pairs += 1
        observed_changes += dps != previous_dps
        i = bisect.bisect_right(times, start)
        j = bisect.bisect_right(times, end)
        if i == 0 or j == len(rows) or any(t["continuity"] != "continuous" for t in rows[i:j+1]):
            continue
        covered += 1
        crossed += i < j
        if dps == previous_dps:
            continue
        changed += 1
        aligned += i < j
        possible += any(t["earliest_at"] and seconds(t["earliest_at"]) <= end
                        and seconds(t["latest_at"]) > start for t in rows[i-1:j+1])
        controls += start < (times[i-1] + times[i]) / 2 <= end
    return dict(pairs=pairs, covered=covered, crossing=crossed, dps_changes=observed_changes,
                covered_changes=changed,
                crossing_changes=aligned, compatible_changes=possible, halfway_changes=controls)


if __name__ == "__main__":
    with open(sys.argv[1]) as source:
        ticks = list(observations(source))
    print(json.dumps(forecasts(ticks)))
    if len(sys.argv) > 2:
        with open(sys.argv[2]) as source:
            print(json.dumps(tower_check(ticks, csv.reader(source, delimiter="\t"))))
