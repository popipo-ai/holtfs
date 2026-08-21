//go:build linux && amd64 && cgo

package holtfs_sdk_ffi

/*
#cgo LDFLAGS: -ldl -lm -lpthread
*/
import "C"
