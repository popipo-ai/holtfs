package holtfspg

import (
	"errors"
	"strings"
	"testing"

	"github.com/jackc/pgx/v5/pgconn"
)

func TestSQLStateBijection(t *testing.T) {
	t.Parallel()
	if len(PgSQLStateToCode) != 20 {
		t.Fatalf("expected 20 SQLSTATE mappings, got %d", len(PgSQLStateToCode))
	}
	if len(CodeToPgSQLState) != 20 {
		t.Fatalf("expected 20 reverse mappings, got %d", len(CodeToPgSQLState))
	}
	for state, code := range PgSQLStateToCode {
		if !strings.HasPrefix(state, "P01") {
			t.Fatalf("unexpected SQLSTATE %q", state)
		}
		if CodeToPgSQLState[code] != state {
			t.Fatalf("reverse mapping mismatch for %s -> %s", state, code)
		}
	}
}

func TestMapPgErrorUnwrapsDetailOnly(t *testing.T) {
	t.Parallel()
	driver := &pgconn.PgError{
		Code:          "P0101",
		Message:       "SECRET raw driver message",
		Detail:        `{"code":"not_found","message":"path not found: /x","hint":"list the parent","path":"/x","constraint":"workspace_path","retryable":false}`,
		Where:         "SECRET where",
		InternalQuery: "SECRET internal query",
		TableName:     "secret_table",
	}
	mapped := MapPgError("stat", driver)
	if mapped.Code != "not_found" {
		t.Fatalf("expected not_found, got %s", mapped.Code)
	}
	if mapped.Message != "path not found: /x" {
		t.Fatalf("unexpected message %q", mapped.Message)
	}
	if mapped.Hint == nil || *mapped.Hint != "list the parent" {
		t.Fatalf("unexpected hint %v", mapped.Hint)
	}
	if mapped.Path == nil || *mapped.Path != "/x" {
		t.Fatalf("unexpected path %v", mapped.Path)
	}
	if mapped.Retryable {
		t.Fatal("not_found must not be retryable")
	}
	line := mapped.JSONLine()
	for _, secret := range []string{"SECRET", "secret_table"} {
		if strings.Contains(line, secret) {
			t.Fatalf("serialized error leaked driver internals: %s", line)
		}
	}
	if !errors.Is(mapped, driver) {
		t.Fatal("mapped error must unwrap to the driver error")
	}
	if mapped.Unwrap() == nil {
		t.Fatal("expected the original driver error to remain available for logging")
	}
}

func TestMapPgErrorMalformedDetailFallsBack(t *testing.T) {
	t.Parallel()
	cases := []string{
		"",
		"not-json",
		`{"code":42,"message":"x"}`,
		`{"code":"not_found"}`,
		`null`,
	}
	for _, detail := range cases {
		driver := &pgconn.PgError{Code: "P0102", Detail: detail, Message: "raw"}
		mapped := MapPgError("mkdir", driver)
		if mapped.Code != "already_exists" {
			t.Fatalf("detail %q: expected already_exists, got %s", detail, mapped.Code)
		}
		if mapped.Constraint == nil || *mapped.Constraint != "kernel_error_detail" {
			t.Fatalf("detail %q: expected malformed-detail fallback, got %v", detail, mapped.Constraint)
		}
		if mapped.Retryable {
			t.Fatalf("detail %q: malformed fallback must not be retryable", detail)
		}
	}
}

func TestMapPgErrorTimeoutAndSanitizedBackend(t *testing.T) {
	t.Parallel()
	timeout := MapPgError("read", &pgconn.PgError{Code: "57014", Message: "SECRET timeout"})
	if timeout.Code != "timeout" || !timeout.Retryable {
		t.Fatalf("expected retryable timeout, got %+v", timeout)
	}
	if strings.Contains(timeout.JSONLine(), "SECRET") {
		t.Fatal("timeout leaked the driver message")
	}

	denied := MapPgError("write", &pgconn.PgError{
		Code:    "42501",
		Message: "SECRET permission denied for table",
		Detail:  "SECRET detail",
	})
	if denied.Code != "backend" || !denied.Retryable {
		t.Fatalf("expected sanitized retryable backend, got %+v", denied)
	}
	if strings.Contains(denied.Message, "SECRET") {
		t.Fatal("backend error leaked the driver message")
	}
	if denied.Constraint == nil || *denied.Constraint != "backend" {
		t.Fatalf("unexpected backend constraint %v", denied.Constraint)
	}
}

type structuralPgError struct {
	state  string
	detail string
}

func (e structuralPgError) Error() string       { return "structural driver failure" }
func (e structuralPgError) SQLState() string    { return e.state }
func (e structuralPgError) ErrorDetail() string { return e.detail }

func TestMapPgErrorStructuralInterface(t *testing.T) {
	t.Parallel()
	mapped := MapPgError("edit", structuralPgError{
		state:  "P0103",
		detail: `{"code":"conflict","message":"pattern is not unique","hint":null,"path":"/x","constraint":"edit_pattern","retryable":false}`,
	})
	if mapped.Code != "conflict" {
		t.Fatalf("expected conflict, got %s", mapped.Code)
	}
	if mapped.Message != "pattern is not unique" {
		t.Fatalf("unexpected message %q", mapped.Message)
	}
}

func TestMapKernelProbeError(t *testing.T) {
	t.Parallel()
	for _, state := range []string{"42883", "3F000", "42P01"} {
		mapped := MapKernelProbeError("capabilities", structuralPgError{state: state})
		if mapped.Code != "schema_missing" {
			t.Fatalf("state %s: expected schema_missing, got %s", state, mapped.Code)
		}
		if mapped.Constraint == nil || *mapped.Constraint != "pg_kernel" {
			t.Fatalf("state %s: unexpected constraint %v", state, mapped.Constraint)
		}
	}
	other := MapKernelProbeError("capabilities", structuralPgError{state: "42501"})
	if other.Code != "backend" {
		t.Fatalf("expected backend fallback, got %s", other.Code)
	}
}

func TestAsError(t *testing.T) {
	t.Parallel()
	original := &Error{Code: "not_found", Message: "missing"}
	wrapped := errors.Join(errors.New("outer"), original)
	found, ok := AsError(wrapped)
	if !ok || found != original {
		t.Fatalf("expected to extract the original *Error, got %v %v", found, ok)
	}
	if _, ok := AsError(errors.New("plain")); ok {
		t.Fatal("plain error must not be reported as *Error")
	}
}
