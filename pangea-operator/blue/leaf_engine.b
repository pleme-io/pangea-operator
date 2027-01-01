use(
  "shiryou/happa",
  %i[admit classes drift_due judge last_slot offsets without_nil]
)

@doc """
class_of: The engine's class for a candidate's kind.
"""
def class_of(raw)
  classes[position(raw, %w[apply change unblocked retry drift])]
end

@doc """
limits_of: The limits of admission, each with what it is when the caller does not say.
"""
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

@doc """
candidate_of: One candidate from the caller's row.
"""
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

@doc """
in_flight_of: What runs now, counted by scope, by drift and by credential.

    in_flight_of({})[:total] #=> 0
"""
def in_flight_of(f)
  {
    total: f["total"] or 0,
    by_scope: f["by_scope"] or {},
    drift_by_scope: f["drift_by_scope"] or {},
    by_credential: f["by_credential"] or {}
  }
end

@doc """
drift_leaf_of: A leaf and when its drift was last checked.

    drift_leaf_of({"name" => "a", "last_check" => 1}) #=> {name: "a", last_check: 1}
"""
def drift_leaf_of(l)
  {name: l["name"], last_check: l["last_check"]}
end

@doc """
view_of: A leaf with its upstreams and its state, without the fields the state lacks.
"""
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

@doc """
admit_row: Which candidates may start, from a JSON row to a JSON answer.
"""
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

@doc """
drift_due_row: Which leaves are due a drift check, from a JSON row to a JSON answer.
"""
def drift_due_row(text)
  c = json_read(text)
  json_write(
    drift_due(map(drift_leaf_of, c["leaves"]), c["now"], c["interval"])
  )
end

@doc """
drift_wait_row: How long until a leaf's next drift check, 0 when it is due. Its place among its siblings spreads the checks over the interval.
"""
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

@doc """
judge_row: What the engine makes of every leaf's state, from a JSON row to a JSON answer.
"""
def judge_row(text)
  c = json_read(text)
  json_write(judge(map(view_of, c["leaves"]), c["cap"]))
end
