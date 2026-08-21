//go:build linux && amd64 && cgo && holtfs_musl

package holtfs_sdk_ffi

/*
// 与 glibc 变体同序：系统库排在静态归档之后（--as-needed 安全）。
#cgo LDFLAGS: ${SRCDIR}/../native/linux_amd64_musl/libholtfs_sdk_ffi.a -ldl -lm -lpthread
*/
import "C"
