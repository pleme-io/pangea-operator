package main

import (
	"os"
	"syscall"
)

const defaultNetwork = NetworkNamespace

func isolate(attr *syscall.SysProcAttr, mode Network) {
	if mode != NetworkNamespace {
		return
	}
	attr.Cloneflags |= syscall.CLONE_NEWUSER | syscall.CLONE_NEWNET
	attr.UidMappings = []syscall.SysProcIDMap{{ContainerID: os.Getuid(), HostID: os.Getuid(), Size: 1}}
	attr.GidMappings = []syscall.SysProcIDMap{{ContainerID: os.Getgid(), HostID: os.Getgid(), Size: 1}}
	attr.GidMappingsEnableSetgroups = false
}

func networkSupported(mode Network) bool { return true }
