package main

import "encoding/json"

type schemaFile struct {
	FormatVersion   string                    `json:"format_version"`
	ProviderSchemas map[string]providerSchema `json:"provider_schemas"`
}

type providerSchema struct {
	Provider          schema            `json:"provider"`
	ResourceSchemas   map[string]schema `json:"resource_schemas"`
	DataSourceSchemas map[string]schema `json:"data_source_schemas"`
}

type schema struct {
	Version int   `json:"version"`
	Block   block `json:"block"`
}

type block struct {
	Attributes map[string]attribute `json:"attributes"`
	BlockTypes map[string]blockType `json:"block_types"`
	Deprecated bool                 `json:"deprecated"`
}

type attribute struct {
	Type       json.RawMessage `json:"type"`
	NestedType *nestedType     `json:"nested_type"`
	Required   bool            `json:"required"`
	Optional   bool            `json:"optional"`
	Computed   bool            `json:"computed"`
	Deprecated bool            `json:"deprecated"`
	Sensitive  bool            `json:"sensitive"`
}

type nestedType struct {
	Attributes  map[string]attribute `json:"attributes"`
	NestingMode string               `json:"nesting_mode"`
}

type blockType struct {
	NestingMode string `json:"nesting_mode"`
	Block       block  `json:"block"`
	MinItems    int    `json:"min_items"`
	MaxItems    int    `json:"max_items"`
}

func (a attribute) settable() bool { return a.Required || a.Optional }

type config struct {
	Module    string           `json:"module"`
	Generator string           `json:"generator"`
	Providers []providerConfig `json:"providers"`
}

type providerConfig struct {
	Name    string   `json:"name"`
	Address string   `json:"address"`
	Source  string   `json:"source"`
	Nixpkgs string   `json:"nixpkgs"`
	Include []string `json:"include"`
}
