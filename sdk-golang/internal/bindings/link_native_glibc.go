//go:build linux && amd64 && cgo && !holtfs_musl

package holtfs_sdk_ffi

/*
// 系统库必须排在静态归档之后：Debian 系链接器默认 --as-needed，若 -lm/-ldl
// 先于归档出现会被整个丢弃，sqlite3/std 的 log/pow/dl* 符号将无法解析。
#cgo LDFLAGS: ${SRCDIR}/../native/linux_amd64_glibc/libholtfs_sdk_ffi.a -ldl -lm -lpthread
*/
import "C"
