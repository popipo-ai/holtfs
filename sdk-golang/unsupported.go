//go:build !linux || !amd64 || !cgo

package holtfs

// The intentionally undefined identifier makes unsupported builds fail with an actionable name.
var _ = HoltFS_requires_Linux_amd64_and_CGO_enabled
