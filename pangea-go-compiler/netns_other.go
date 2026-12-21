//go:build !linux

package main

import "syscall"

const defaultNetwork = NetworkPolicyOnly

func isolate(*syscall.SysProcAttr, Network) {}

func networkSupported(mode Network) bool { return mode == NetworkPolicyOnly }
