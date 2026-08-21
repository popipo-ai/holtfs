//go:build linux && amd64 && cgo && !holtfs_musl

package holtfs_sdk_ffi

/*
#cgo LDFLAGS: ${SRCDIR}/../native/linux_amd64_glibc/libholtfs_sdk_ffi.a
*/
import "C"
