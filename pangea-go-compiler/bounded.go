package main

import (
	"fmt"
	"os"
	"strconv"
	"syscall"
)

const boundedVerb = "__bounded"

func runBounded(args []string) {
	if len(args) != 2 {
		fmt.Fprintln(os.Stderr, "usage: __bounded <memory-bytes> <binary>")
		os.Exit(2)
	}
	mem, err := strconv.ParseUint(args[0], 10, 64)
	if err != nil {
		fmt.Fprintln(os.Stderr, "memory bound:", err)
		os.Exit(2)
	}
	if err := limitMemory(mem); err != nil {
		fmt.Fprintln(os.Stderr, "memory bound:", err)
		os.Exit(2)
	}
	err = syscall.Exec(args[1], []string{args[1]}, os.Environ())
	fmt.Fprintln(os.Stderr, "exec:", err)
	os.Exit(2)
}
