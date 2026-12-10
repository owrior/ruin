SELECT sum(coalesce(raw, 0) * 1000000 + coalesce(lo, 0) * 10000 + coalesce(hi, 0) * 100 + coalesce(total, 0)) FROM readings
