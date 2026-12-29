//go:build !linux && !darwin

package e4boundary

func Start(func(func(uint64, uint64, uint64))) func(bool) { return func(bool) {} }
