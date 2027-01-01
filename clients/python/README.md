# The Python client of the pangea-operator API

Up: [contracts](../../contracts). Nothing here is written by hand: `api.py` comes from `contracts/operator-api.openapi.json` by the row `python-client` in `contracts/forge-gen.toml`, and a check holds it to the contract.

```mermaid
flowchart LR
  C[CRD structs] --> J[operator-api.json] --> O[OpenAPI document] --> P[this client]
```

| You want | Do |
|---|---|
| another language | one more row in `contracts/forge-gen.toml` |
| a new field or kind | change the CRD struct, then `forge-gen generate --manifest forge-gen.toml` in `contracts/` |
| to call it | `with Client("https://...", token) as c: c.infrastructure_template_list()` |
