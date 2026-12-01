use(
  "shiryou/happa",
  %i[admit classes drift_due judge last_slot offsets without_nil]
)

def class_of(raw)
  classes[position(raw, %w[apply change unblocked retry drift])]
end

def limits_of(k)
  {
    global: k["global"],
    per_scope: k["per_scope"],
    scope_caps: k["scope_caps"] or {},
    per_credential: k["per_credential"] or 0,
    drift_share_permille: k["drift_share_permille"] or 500,
    priority: if k["priority"] == "off"
      :off
    else
      :on
    end
  }
end

def candidate_of(x)
  {
    name: x["name"],
    scope: x["scope"],
    credential: x["credential"],
    class: class_of(x["class"]),
    depth: x["depth"],
    since: x["since"]
  }
end

def in_flight_of(f)
  {
    total: f["total"] or 0,
    by_scope: f["by_scope"] or {},
    drift_by_scope: f["drift_by_scope"] or {},
    by_credential: f["by_credential"] or {}
  }
end

def drift_leaf_of(l)
  {name: l["name"], last_check: l["last_check"]}
end

def view_of(l)
  s = l["state"]
  {
    name: l["name"],
    upstreams: l["upstreams"],
    state: without_nil(
      {
        kind: s["kind"],
        reason: s["reason"],
        since: s["since"],
        state: s["state"],
        until: s["until"]
      }
    )
  }
end

def admit_row(text)
  c = json_read(text)
  json_write(
    admit(
      map(candidate_of, c["candidates"]),
      limits_of(c["caps"]),
      in_flight_of(c["in_flight"])
    )
  )
end

def drift_due_row(text)
  c = json_read(text)
  json_write(
    drift_due(map(drift_leaf_of, c["leaves"]), c["now"], c["interval"])
  )
end

def drift_wait_row(text)
  c = json_read(text)
  leaf = drift_leaf_of(c["leaf"])
  now = c["now"]
  interval = c["interval"]
  others = map(
    (n) -> {name: n, last_check: now},
    filter((n) -> n != leaf[:name], c["siblings"])
  )
  if member?(leaf[:name], drift_due(append(others, [leaf]), now, interval))
    json_write(0)
  else
    placed = offsets(append(c["siblings"], [leaf[:name]]), interval)
    offset = get(placed, leaf[:name])
    slot = last_slot(offset, now, interval)
    next = if slot.nil?
      offset
    else
      slot + blue::max(interval, 1)
    end
    json_write(blue::max(next - now, 0))
  end
end

def judge_row(text)
  c = json_read(text)
  json_write(judge(map(view_of, c["leaves"]), c["cap"]))
end
