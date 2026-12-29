//go:build !linux && !darwin

package main

import "net/http"

func traceEgress(req *http.Request, _ string) (*http.Request, func(int)) { return req, nil }

func startEgressBoundary() func(bool) { return func(bool) {} }
