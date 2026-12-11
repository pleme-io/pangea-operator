@moduledoc """
sekkeizu (設計図, a blueprint) — a leaf's Terraform JSON body as values: parts, typed references, variables, locals, providers, meta-arguments and guards.

A part is one block of a body: a `resource`, a `data` source, an `output`, a
`variable`, a `locals` map or a `provider` configuration. `attr`, `var` and
`local` give a typed `reference`, so nothing mistakes a reference for text;
`body` renders each as an interpolation. `lifecycle` and `depends_on` set a
part's meta-arguments, and a provider part under `provider:` routes a
resource to an aliased configuration. `body` refuses a part alone when its
address repeats, its provider has no known source, an option is unknown or it
refers to something the body does not declare; the parts beside it stand.
`guard` and `guards` add a house's own static checks over the parts.

    body([])[:config] #=> {}
"""

use("kyohi", %i[refusal standing])
use("retsu", %i[first is_empty size])

@doc """
reference: a typed reference to what a body declares: the address it names (`aws_vpc.main`, `data.aws_ami.x`, `var.region`, `local.tags`) and the attribute it reads, nil for a variable or a local. `body` renders it as an interpolation.

    reference("aws_vpc.main", "id").address #=> "aws_vpc.main"
"""
record reference(address: Str, attr)

@doc """
guard: a house's own static check over a body's parts: a name and a function from a part to the list of reasons it fails, empty when it passes.

    guard("no-public", (_p) -> []).name #=> "no-public"
"""
record guard(name: Str, check)

@doc """
resource: one Terraform resource as a part of a body.

    resource("aws_vpc", "main", {cidr_block: "10.0.0.0/16"})[:address] #=> "aws_vpc.main"
"""
def resource(type, name, attrs)
  {block: "resource", type:, name:, attrs:, address: "#{type}.#{name}"}
end

@doc """
data: one Terraform data source as a part of a body.

    data("aws_vpc", "net", {})[:address] #=> "data.aws_vpc.net"
"""
def data(type, name, attrs)
  r = resource(type, name, attrs)
  assoc(assoc(r, :block, "data"), :address, "data.#{r[:address]}")
end

@doc """
output: one Terraform output as a part of a body.

    output("vpc_id", "x")[:attrs] #=> {value: "x"}
"""
def output(name, value)
  {
    block: "output",
    type: nil,
    name:,
    attrs: {value:},
    address: "output.#{name}"
  }
end

@doc """
ref: an interpolation that reads one attribute of a resource, as text; a data source's type starts with `data.`. `attr` gives the same reference typed.

    ref("aws_vpc", "main", "id") #=> "${aws_vpc.main.id}"
"""
def ref(type, name, attr)
  "${#{type}.#{name}.#{attr}}"
end

@doc """
whys_of: a part with more reasons it cannot stand; a part with none keeps its shape.

    whys_of(output("a", 1), ["no"])[:whys] #=> ["no"]
"""
def whys_of(p, whys)
  if is_empty(whys)
    p
  else
    assoc(p, :whys, append(p[:whys] or [], whys))
  end
end

@doc """
unknown: a reason for each key of opts that is not one of known.

    unknown({colour: 1}, [:type], "variable") #=> ["variable has no option colour"]
"""
def unknown(opts, known, what)
  map(
    (k) -> "#{what} has no option #{k}",
    filter((k) -> not member?(k, known), map((e) -> e[0], map_entries(opts)))
  )
end

@doc """
variable_options: the options `variable` takes, Terraform's own argument names.

    member?(:sensitive, variable_options) #=> true
"""
def variable_options()
  %i[default description nullable sensitive type]
end

@doc """
variable: one input variable as a part of a body; its options are Terraform's (`type`, `default`, `description`, `sensitive`, `nullable`), and an unknown one refuses the part.

    variable("region", {type: "string"})[:address] #=> "var.region"
"""
def variable(name, opts)
  whys_of(
    {block: "variable", type: nil, name:, attrs: opts, address: "var.#{name}"},
    unknown(opts, variable_options, "variable")
  )
end

@doc """
locals: named values as a part of a body; each key is its own address, so a key two parts declare is refused in the later one.

    locals({env: "dev"})[:addresses] #=> ["local.env"]
"""
def locals(values)
  addresses = map((e) -> "local.#{e[0]}", map_entries(values))
  {
    block: "locals",
    type: nil,
    name: nil,
    attrs: values,
    address: join(addresses, ", "),
    addresses:
  }
end

@doc """
provider: one provider configuration as a part of a body; `alias` names an extra configuration, and a resource reaches it with `provider:` set to this part.

    provider("aws", {alias: "us_east_1", region: "us-east-1"})[:address] #=> "provider.aws.us_east_1"
"""
def provider(name, opts)
  alias_name = opts[:alias]
  {
    block: "provider",
    type: name,
    name: alias_name,
    attrs: opts,
    address: if alias_name.nil?
      "provider.#{name}"
    else
      "provider.#{name}.#{alias_name}"
    end
  }
end

@doc """
attr: a typed reference to one attribute of a resource or data source part.

    expression(attr(resource("aws_vpc", "main", {}), "id")) #=> "aws_vpc.main.id"
"""
def attr(p, name)
  if not member?(p[:block], %w[resource data variable])
    raise(:bad_option, "#{p[:address]} is not a value a reference can read")
  end
  reference(p[:address], name)
end

@doc """
var: a typed reference to an input variable.

    interpolation(var("region")) #=> "${var.region}"
"""
def var(name)
  reference("var.#{name}", nil)
end

@doc """
local: a typed reference to a named local value.

    interpolation(local("tags")) #=> "${local.tags}"
"""
def local(name)
  reference("local.#{name}", nil)
end

@doc """
expression: a reference as Terraform writes it inside an interpolation.

    expression(var("x")) #=> "var.x"
"""
def expression(r)
  if r.attr.nil?
    r.address
  else
    "#{r.address}.#{r.attr}"
  end
end

@doc """
interpolation: a reference rendered as a string a Terraform JSON body reads.

    interpolation(reference("aws_vpc.main", "id")) #=> "${aws_vpc.main.id}"
"""
def interpolation(r)
  "${#{expression(r)}}"
end

@doc """
blocks: the blocks a part may be, the ones a body places.

    member?("locals", blocks) #=> true
"""
def blocks()
  %w[resource data output variable locals provider]
end

@doc """
part?: whether a value is a part a body places.

    part?(output("a", 1)) #=> true
"""
def part?(v)
  map?(v) and
    not reference?(v) and
    member?(v[:block], blocks) and
    string?(v[:address])
end

@doc """
bare: a part as Terraform names it where a meta-argument wants an address: a provider as `aws.alias`, anything else by its address.

    bare(provider("aws", {alias: "e"})) #=> "aws.e"
"""
def bare(p)
  if p[:block] == "provider"
    if p[:name].nil?
      p[:type]
    else
      "#{p[:type]}.#{p[:name]}"
    end
  else
    p[:address]
  end
end

@doc """
typed: every reference and part held anywhere in a value, in the order met.

    typed({a: [var("x")], b: 1}) #=> [var("x")]
"""
def typed(v)
  if reference?(v) or part?(v)
    [v]
  elsif map?(v)
    retsu::flat_map(map_entries(v), (e) -> typed(e[1]))
  elsif list?(v)
    retsu::flat_map(v, typed)
  else
    []
  end
end

@doc """
rendered: a value with every reference written as an interpolation and every part as its bare name; a value holding neither is returned as it came.

    rendered({vpc_id: attr(resource("aws_vpc", "m", {}), "id")}) #=> {vpc_id: "${aws_vpc.m.id}"}
"""
def rendered(v)
  if is_empty(typed(v))
    v
  elsif reference?(v)
    interpolation(v)
  elsif part?(v)
    bare(v)
  elsif map?(v)
    reduce((acc, e) -> assoc(acc, e[0], rendered(e[1])), {}, map_entries(v))
  else
    map(rendered, v)
  end
end

@doc """
addresses_of: every address a part declares: one for most, one per key for `locals`.

    addresses_of(output("a", 1)) #=> ["output.a"]
"""
def addresses_of(p)
  p[:addresses] or [p[:address]]
end

@doc """
mentions: the addresses a part refers to through its typed references and meta-arguments.

    mentions(output("a", var("x"))) #=> ["var.x"]
"""
def mentions(p)
  distinct(
    map(
      fn(t)
        if reference?(t)
          t.address
        else
          t[:address]
        end
      end,
      typed(p[:attrs])
    )
  )
end

@doc """
lifecycle_options: the options `lifecycle` takes, Terraform's own argument names.

    member?(:prevent_destroy, lifecycle_options) #=> true
"""
def lifecycle_options()
  %i[create_before_destroy ignore_changes prevent_destroy]
end

@doc """
lifecycle_whys: why lifecycle options cannot stand on a part: an unknown option, a flag that is not true or false, ignore_changes that is neither :all nor a list of attribute names, or a part that is not a resource.

    lifecycle_whys(resource("a_b", "c", {}), {prevent_destroy: "yes"}) #=> ["lifecycle prevent_destroy is not true or false"]
"""
def lifecycle_whys(p, opts)
  flags = retsu::flat_map(
    %i[create_before_destroy prevent_destroy],
    fn(k)
      if get(opts, k).nil? or boolean?(get(opts, k))
        []
      else
        ["lifecycle #{k} is not true or false"]
      end
    end
  )
  ic = opts[:ignore_changes]
  ignore = if ic.nil? or ic == :all or list?(ic) and every?(string?, ic)
    []
  else
    ["lifecycle ignore_changes is neither :all nor a list of attribute names"]
  end
  block = if p[:block] == "resource"
    []
  else
    ["lifecycle applies to a resource, not to #{p[:address]}"]
  end
  append(
    append(append(unknown(opts, lifecycle_options, "lifecycle"), block), flags),
    ignore
  )
end

@doc """
lifecycle: a resource with lifecycle meta-arguments merged into its own: `prevent_destroy`, `create_before_destroy` and `ignore_changes` (`:all` or attribute names); a bad option refuses the part alone.

    lifecycle(resource("a_b", "c", {}), {prevent_destroy: true})[:attrs] #=> {lifecycle: {prevent_destroy: true}}
"""
def lifecycle(p, opts)
  whys = lifecycle_whys(p, opts)
  if not is_empty(whys)
    whys_of(p, whys)
  else
    written = if opts[:ignore_changes] == :all
      assoc(opts, :ignore_changes, "all")
    else
      opts
    end
    merged = reduce(
      (acc, e) -> assoc(acc, e[0], e[1]),
      p[:attrs][:lifecycle] or {},
      map_entries(written)
    )
    assoc(p, :attrs, assoc(p[:attrs], :lifecycle, merged))
  end
end

@doc """
depends_on: a part that waits on other resource or data parts, added to any it already waits on; anything else refuses the part.

    depends_on(output("o", 1), [resource("a_b", "c", {})])[:attrs][:depends_on] #=> [resource("a_b", "c", {})]
"""
def depends_on(p, upstreams)
  bad = filter(
    (u) -> not (part?(u) and member?(u[:block], %w[resource data])),
    upstreams
  )
  whys = append(
    map((u) -> "depends_on takes resource and data parts, not #{u}", bad),
    if member?(p[:block], %w[resource data output])
      []
    else
      [
        "depends_on applies to a resource, data source or output, not to #{p[:address]}"
      ]
    end
  )
  if not is_empty(whys)
    whys_of(p, whys)
  else
    assoc(
      p,
      :attrs,
      assoc(
        p[:attrs],
        :depends_on,
        append(p[:attrs][:depends_on] or [], upstreams)
      )
    )
  end
end

@doc """
meta_whys: why a part's typed values cannot stand: a part held anywhere but `provider:` and `depends_on`, or a `provider:` that is not a configuration of the part's own provider.

    meta_whys(resource("aws_vpc", "m", {provider: provider("google", {})})) #=> ["provider: aws_vpc takes an aws configuration, not provider.google"]
"""
def meta_whys(p)
  attrs = p[:attrs]
  loose = filter(part?, typed(dissoc(dissoc(attrs, :provider), :depends_on)))
  held = map(
    (q) -> "#{q[:address]} is held as a value; read it with attr(part, name)",
    loose
  )
  pv = attrs[:provider]
  routed = if pv.nil? or string?(pv)
    []
  elsif not (part?(pv) and pv[:block] == "provider")
    ["provider: takes a provider part"]
  elsif p[:type].nil? or provider_of(p[:type]) != provider_of(pv[:type])
    [
      "provider: #{p[:type]} takes an #{provider_of(p[:type] or "")} configuration, not #{pv[:address]}"
    ]
  else
    []
  end
  append(held, routed)
end

@doc """
provider_sources: each provider's local name and its registry source, the table pangea-operator's `ruby/provider_registry.rs` holds, so a JSON body declares what it uses.

    provider_sources["aws"] #=> "hashicorp/aws"
"""
def provider_sources()
  {
    "aws" => "hashicorp/aws",
    "azurerm" => "hashicorp/azurerm",
    "google" => "hashicorp/google",
    "gcp" => "hashicorp/google",
    "kubernetes" => "hashicorp/kubernetes",
    "helm" => "hashicorp/helm",
    "null" => "hashicorp/null",
    "random" => "hashicorp/random",
    "tls" => "hashicorp/tls",
    "local" => "hashicorp/local",
    "external" => "hashicorp/external",
    "archive" => "hashicorp/archive",
    "time" => "hashicorp/time",
    "cloudflare" => "cloudflare/cloudflare",
    "github" => "integrations/github",
    "datadog" => "DataDog/datadog",
    "akeyless" => "akeyless-community/akeyless",
    "hcloud" => "hetznercloud/hcloud",
    "splunk" => "splunk/splunk",
    "porkbun" => "marcfrederick/porkbun"
  }
end

@doc """
provider_of: the provider local name a resource type belongs to: everything before its first underscore.

    provider_of("aws_iam_role") #=> "aws"
"""
def provider_of(type)
  first(split(type, "_"))
end

@doc """
part_whys: why a part cannot stand in a body on its own: its provider has no known source, an option or meta-argument was refused, or it holds a part as a value.

    part_whys(resource("nope_thing", "x", {})) #=> ["provider nope has no known source"]
"""
def part_whys(p)
  source = if p[:type].nil? or
      get(provider_sources, provider_of(p[:type])) != nil
    []
  else
    ["provider #{provider_of(p[:type])} has no known source"]
  end
  append(append(source, p[:whys] or []), meta_whys(p))
end

@doc """
placed: a block map with one more part in it: under its type when it has one, a provider's configurations as one object or a list of them, and locals merged key by key.

    placed({}, output("a", 1)) #=> {"a" => {value: 1}}
"""
def placed(block, p)
  if p[:block] == "locals"
    reduce((acc, e) -> assoc(acc, e[0], e[1]), block, map_entries(p[:attrs]))
  elsif p[:block] == "provider"
    prior = get(block, p[:type])
    assoc(
      block,
      p[:type],
      if prior.nil?
        p[:attrs]
      elsif list?(prior)
        retsu::push(prior, p[:attrs])
      else
        [prior, p[:attrs]]
      end
    )
  elsif p[:type].nil?
    assoc(block, p[:name], p[:attrs])
  else
    assoc(
      block,
      p[:type],
      assoc(get(block, p[:type]) or {}, p[:name], p[:attrs])
    )
  end
end

@doc """
owners: each address the parts declare, mapped to the index of the first part that declares it.

    owners([output("a", 1), output("a", 2)]) #=> {"output.a" => 0}
"""
def owners(parts)
  reduce(
    fn(acc, i)
      reduce(
        fn(m, a)
          if get(m, a).nil?
            assoc(m, a, i)
          else
            m
          end
        end,
        acc,
        addresses_of(parts[i])
      )
    end,
    {},
    range(0, size(parts))
  )
end

@doc """
settled: each part's reasons once every reference is checked against the parts that stand, again until nothing more falls; a part that refers to a refused or absent part falls too, and the rest stand.

    settled([output("a", var("x"))], [[]]) #=> [["refers to var.x, which this body does not declare"]]
"""
def settled(parts, marks)
  declared = reduce(
    fn(acc, i)
      if is_empty(marks[i])
        reduce((m, a) -> assoc(m, a, true), acc, addresses_of(parts[i]))
      else
        acc
      end
    end,
    {},
    range(0, size(parts))
  )
  next = map(
    fn(i)
      if is_empty(marks[i])
        map(
          (a) -> "refers to #{a}, which this body does not declare",
          filter((a) -> get(declared, a).nil?, mentions(parts[i]))
        )
      else
        marks[i]
      end
    end,
    range(0, size(parts))
  )
  if next == marks
    marks
  else
    settled(parts, next)
  end
end

@doc """
body: the Terraform JSON of a list of parts, with `terraform.required_providers` derived from the types it uses and every typed reference rendered; a duplicate address, an unknown provider, a refused option or a reference to what the body does not declare is a refusal of that part alone, and the rest stands.

    body([])[:config] #=> {}
"""
def body(parts)
  first_of = owners(parts)
  own = map(
    fn(i)
      p = parts[i]
      append(
        map(
          (a) -> "#{a} declared twice; the first stands",
          filter((a) -> get(first_of, a) != i, addresses_of(p))
        ),
        part_whys(p)
      )
    end,
    range(0, size(parts))
  )
  whys = settled(parts, own)
  marks = map(
    fn(i)
      map((w) -> refusal(:invalid, "#{parts[i][:address]}: #{w}"), whys[i])
    end,
    range(0, size(parts))
  )
  sound = standing(parts, marks)
  config_blocks = reduce(
    fn(acc, p)
      assoc(
        acc,
        p[:block],
        placed(get(acc, p[:block]) or {}, assoc(p, :attrs, rendered(p[:attrs])))
      )
    end,
    {},
    sound
  )
  used = distinct(
    map(provider_of, filter((t) -> t != nil, map((p) -> p[:type], sound)))
  )
  required = reduce(
    (acc, n) -> assoc(acc, n, {source: get(provider_sources, n)}),
    {},
    used
  )
  config = if is_empty(used)
    config_blocks
  else
    assoc(config_blocks, "terraform", {required_providers: required})
  end
  {config:, refusals: retsu::flat_map(marks, (r) -> r)}
end

@doc """
guards: the parts every guard passes, and a refusal for each reason a guard gives, naming the part and the guard; a part one guard fails is refused alone.

    guards([output("a", 1)], [guard("never", (_p) -> ["no"])])[:parts] #=> []
"""
def guards(parts, rules)
  marks = map(
    fn(p)
      retsu::flat_map(
        rules,
        fn(g)
          check = g.check
          map(
            (w) -> refusal(:invalid, "#{p[:address]}: #{g.name}: #{w}"),
            check(p)
          )
        end
      )
    end,
    parts
  )
  {parts: standing(parts, marks), refusals: retsu::flat_map(marks, (r) -> r)}
end

test "an empty body declares nothing and needs no provider"
  assert body([]) == {config: {}, refusals: []}
  assert guards([], [guard("never", (_p) -> ["no"])]) ==
    {parts: [], refusals: []}
  assert rendered({}) == {}
  assert typed([]) == []
end

test "a body places each part by block and type and declares the providers it uses"
  vpc = resource("aws_vpc", "main", {cidr_block: "10.0.0.0/16"})
  b = body(
    [
      vpc,
      resource("aws_subnet", "a", {vpc_id: ref("aws_vpc", "main", "id")}),
      resource("aws_subnet", "b", {vpc_id: attr(vpc, "id")}),
      data("aws_caller_identity", "me", {}),
      output("vpc_id", ref("aws_vpc", "main", "id"))
    ]
  )
  assert b[:refusals] == []
  assert b[:config]["resource"]["aws_subnet"]["a"][:vpc_id] ==
    "${aws_vpc.main.id}"
  assert b[:config]["resource"]["aws_subnet"]["b"] ==
    b[:config]["resource"]["aws_subnet"]["a"]
  assert b[:config]["data"]["aws_caller_identity"]["me"] == {}
  assert b[:config]["output"]["vpc_id"] == {value: "${aws_vpc.main.id}"}
  assert b[:config]["terraform"] ==
    {required_providers: {"aws" => {source: "hashicorp/aws"}}}
  assert ref("data.aws_vpc", "net", "id") == "${data.aws_vpc.net.id}"
end

test "a provider alias renders as Terraform documents it, and a resource routed to it names it bare"
  east = provider("aws", {alias: "us_east_1", region: "us-east-1"})
  home = provider("aws", {region: "sa-east-1"})
  cert = resource(
    "aws_acm_certificate",
    "c",
    {provider: east, domain_name: "x"}
  )
  b = body([home, east, cert])
  assert b[:refusals] == []
  assert b[:config]["resource"]["aws_acm_certificate"]["c"][:provider] ==
    "aws.us_east_1"
  assert b[:config]["provider"]["aws"] ==
    [{region: "sa-east-1"}, {alias: "us_east_1", region: "us-east-1"}]
  assert body([east])[:config]["provider"] ==
    {"aws" => {alias: "us_east_1", region: "us-east-1"}}
  assert get(
    get(
      json_read(json_stringify(b[:config]))["resource"]["aws_acm_certificate"],
      "c"
    ),
    "provider"
  ) == "aws.us_east_1"
end

test "variables, locals and typed references render as interpolations"
  b = body(
    [
      variable("region", {type: "string", default: "sa-east-1"}),
      locals({env: "dev", owner: var("region")}),
      resource(
        "aws_s3_bucket",
        "b",
        {bucket: local("env"), tags: {r: var("region")}}
      )
    ]
  )
  assert b[:refusals] == []
  assert b[:config]["variable"]["region"] ==
    {type: "string", default: "sa-east-1"}
  assert b[:config]["locals"] == {env: "dev", owner: "${var.region}"}
  assert b[:config]["resource"]["aws_s3_bucket"]["b"] ==
    {bucket: "${local.env}", tags: {r: "${var.region}"}}
  assert not reference?(ref("aws_vpc", "main", "id"))
  assert reference?(var("region"))
end

test "lifecycle and depends_on set meta-arguments and refuse a bad option on their part alone"
  vpc = resource("aws_vpc", "main", {cidr_block: "10.0.0.0/16"})
  kept = lifecycle(
    lifecycle(vpc, {prevent_destroy: true}),
    {ignore_changes: ["tags"]}
  )
  assert kept[:attrs][:lifecycle] ==
    {prevent_destroy: true, ignore_changes: ["tags"]}
  assert lifecycle(vpc, {ignore_changes: :all})[:attrs][:lifecycle] ==
    {ignore_changes: "all"}
  sub = depends_on(resource("aws_subnet", "a", {}), [vpc])
  bad = lifecycle(
    resource("aws_vpc", "x", {}),
    {prevent_destroy: "yes", colour: 1}
  )
  b = body([kept, sub, bad, lifecycle(output("o", 1), {prevent_destroy: true})])
  assert b[:config]["resource"]["aws_subnet"]["a"] ==
    {depends_on: ["aws_vpc.main"]}
  assert b[:config]["resource"]["aws_vpc"] ==
    {
      "main" => {
        cidr_block: "10.0.0.0/16",
        lifecycle: {prevent_destroy: true, ignore_changes: ["tags"]}
      }
    }
  assert size(b[:refusals]) == 3
  assert b[:config]["output"].nil?
  assert size(depends_on(vpc, ["aws_subnet.a"])[:whys]) == 1
end

test "a duplicate address or an unknown provider is refused alone and the rest stands"
  b = body(
    [
      resource("aws_vpc", "main", {cidr_block: "10.0.0.0/16"}),
      resource("aws_vpc", "main", {cidr_block: "10.9.0.0/16"}),
      resource("nope_thing", "x", {}),
      output("o", 1),
      locals({a: 1}),
      locals({a: 2, b: 3})
    ]
  )
  assert kyohi::kinds(b[:refusals]) == %i[invalid invalid invalid]
  assert b[:config]["resource"] ==
    {"aws_vpc" => {"main" => {cidr_block: "10.0.0.0/16"}}}
  assert b[:config]["output"] == {"o" => {value: 1}}
  assert b[:config]["locals"] == {a: 1}
end

test "a reference to what the body does not declare is refused, and so is what leans on it"
  vpc = resource("aws_vpc", "main", {})
  east = provider("aws", {alias: "e"})
  sub = resource("aws_subnet", "a", {vpc_id: attr(vpc, "id")})
  b = body(
    [
      sub,
      output("subnet", attr(sub, "id")),
      resource("aws_s3_bucket", "b", {provider: east}),
      resource("aws_s3_bucket", "c", {nested: {held: vpc}}),
      resource("aws_s3_bucket", "d", {provider: provider("google", {})}),
      output("kept", 1)
    ]
  )
  assert size(b[:refusals]) == 5
  assert b[:config]["output"] == {"kept" => {value: 1}}
  assert b[:config]["resource"].nil?
  assert kyohi::raised(() -> attr(output("o", 1), "id")) == :bad_option
  held = body([vpc, resource("aws_s3_bucket", "c", {nested: {held: vpc}})])
  assert held[:refusals] ==
    [
      refusal(
        :invalid,
        "aws_s3_bucket.c: aws_vpc.main is held as a value; read it with attr(part, name)"
      )
    ]
end

test "a guard refuses the parts it fails, naming itself, and the rest pass"
  public = guard(
    "no-public-buckets",
    fn(p)
      if p[:attrs][:acl] == "public-read"
        ["the bucket is public"]
      else
        []
      end
    end
  )
  open = resource("aws_s3_bucket", "open", {acl: "public-read"})
  shut = resource("aws_s3_bucket", "shut", {acl: "private"})
  g = guards([open, shut], [public])
  assert g[:parts] == [shut]
  assert g[:refusals] ==
    [
      refusal(
        :invalid,
        "aws_s3_bucket.open: no-public-buckets: the bucket is public"
      )
    ]
  assert guards([open, shut], [])[:parts] == [open, shut]
end
