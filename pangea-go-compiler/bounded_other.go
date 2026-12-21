//go:build !linux

package main

const memoryBoundEnforced = false

func limitMemory(uint64) error { return nil }
