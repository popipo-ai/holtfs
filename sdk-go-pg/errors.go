package holtfspg

import (
	"encoding/json"
	"errors"
	"fmt"
	"strings"

	"github.com/jackc/pgx/v5/pgconn"
)

// Error is the stable, machine-readable HoltFS failure. It carries exactly the
// six fields of the agent-facing error contract (0024 §5.2).
type Error struct {
	Code       string  `json:"code"`
	Message    string  `json:"message"`
	Hint       *string `json:"hint"`
	Path       *string `json:"path"`
	Constraint *string `json:"constraint"`
	Retryable  bool    `json:"retryable"`

	cause error
}

// FsError is an alias for Error retained for API discoverability.
type FsError = Error

// Error implements the error interface.
func (e *Error) Error() string {
	if e == nil {
		return ""
	}
	return e.Message
}

// Unwrap exposes the original driver error for host-side logging. The wrapped
// error is never serialized by JSONLine.
func (e *Error) Unwrap() error {
	if e == nil {
		return nil
	}
	return e.cause
}

// JSONLine renders the six-field error as one compact JSON line.
func (e *Error) JSONLine() string {
	if e == nil {
		return "{}\n"
	}
	encoded, err := json.Marshal(e)
	if err != nil {
		return `{"code":"internal","message":"failed to encode error","hint":null,"path":null,"constraint":"error_encoding","retryable":false}` + "\n"
	}
	return string(encoded) + "\n"
}

// AsError extracts a *Error from an error chain.
func AsError(err error) (*Error, bool) {
	var target *Error
	if errors.As(err, &target) {
		return target, true
	}
	return nil, false
}

// PgSQLStateToCode maps every kernel SQLSTATE to its stable Error.Code.
var PgSQLStateToCode = map[string]string{
	"P0101": "not_found",
	"P0102": "already_exists",
	"P0103": "conflict",
	"P0104": "idempotency_conflict",
	"P0105": "unsupported",
	"P0106": "unsupported_syntax",
	"P0107": "invalid_input",
	"P0108": "invalid_path",
	"P0109": "wrong_kind",
	"P0110": "not_empty",
	"P0111": "quota_exceeded",
	"P0112": "is_directory",
	"P0113": "timeout",
	"P0114": "backend",
	"P0115": "dialect_mismatch",
	"P0116": "schema_missing",
	"P0117": "schema_version_too_old",
	"P0118": "layout_invalid",
	"P0119": "layout_contract_violation",
	"P0120": "internal",
}

// CodeToPgSQLState is the reverse of PgSQLStateToCode.
var CodeToPgSQLState = buildReverseStates()

func buildReverseStates() map[string]string {
	reversed := make(map[string]string, len(PgSQLStateToCode))
	for state, code := range PgSQLStateToCode {
		reversed[code] = state
	}
	return reversed
}

// sqlStateReporter is the structural contract implemented by pgx and by other
// pure-Go PostgreSQL drivers and test doubles.
type sqlStateReporter interface {
	SQLState() string
}

// errorDetailReporter optionally exposes the sanitized DETAIL payload.
type errorDetailReporter interface {
	ErrorDetail() string
}

type pgErrorParts struct {
	state  string
	detail string
	known  bool
}

// pgErrorPartsOf extracts only SQLSTATE and DETAIL. Message, Where,
// InternalQuery and TableName are deliberately never read.
func pgErrorPartsOf(err error) pgErrorParts {
	var pgErr *pgconn.PgError
	if errors.As(err, &pgErr) {
		return pgErrorParts{state: pgErr.Code, detail: pgErr.Detail, known: true}
	}
	var stateReporter sqlStateReporter
	if errors.As(err, &stateReporter) {
		parts := pgErrorParts{state: stateReporter.SQLState(), known: true}
		var detailReporter errorDetailReporter
		if errors.As(err, &detailReporter) {
			parts.detail = detailReporter.ErrorDetail()
		}
		return parts
	}
	return pgErrorParts{}
}

// MapPgError maps a driver error to a *Error using only SQLSTATE and the
// sanitized DETAIL JSON.
func MapPgError(op string, err error) *Error {
	if err == nil {
		return nil
	}
	var existing *Error
	if errors.As(err, &existing) {
		return existing
	}
	parts := pgErrorPartsOf(err)
	if parts.known {
		if code, ok := PgSQLStateToCode[parts.state]; ok {
			return decodeDetail(code, parts.detail, err)
		}
		if parts.state == "57014" {
			return &Error{
				Code:       "timeout",
				Message:    fmt.Sprintf("%s: database query timed out", op),
				Hint:       stringPointer("narrow the operation or raise the statement timeout"),
				Constraint: stringPointer("statement_timeout"),
				Retryable:  true,
				cause:      err,
			}
		}
	}
	return &Error{
		Code:       "backend",
		Message:    fmt.Sprintf("%s: the database rejected the request", op),
		Hint:       stringPointer("the failure is sanitized; retry, then inspect host logs if it persists"),
		Constraint: stringPointer("backend"),
		Retryable:  true,
		cause:      err,
	}
}

// MapKernelProbeError maps an open-time probe failure. A missing
// function/schema means the kernel was never installed; everything else
// follows MapPgError.
func MapKernelProbeError(op string, err error) *Error {
	if err == nil {
		return nil
	}
	var existing *Error
	if errors.As(err, &existing) {
		return existing
	}
	switch pgErrorPartsOf(err).state {
	case "42883", "3F000", "42P01":
		return &Error{
			Code:       "schema_missing",
			Message:    fmt.Sprintf("%s: the PostgreSQL function kernel is not installed in this schema", op),
			Hint:       stringPointer("run `holtfs migrate up` (or `holtfs kernel emit`) before opening the client"),
			Constraint: stringPointer("pg_kernel"),
			Retryable:  false,
			cause:      err,
		}
	default:
		return MapPgError(op, err)
	}
}

func decodeDetail(code, detail string, cause error) *Error {
	if detail == "" {
		return malformedDetail(code, cause)
	}
	var raw map[string]json.RawMessage
	if err := json.Unmarshal([]byte(detail), &raw); err != nil || raw == nil {
		return malformedDetail(code, cause)
	}
	decodedCode, ok := jsonString(raw["code"])
	if !ok {
		return malformedDetail(code, cause)
	}
	message, ok := jsonString(raw["message"])
	if !ok {
		return malformedDetail(code, cause)
	}
	result := &Error{
		Code:       decodedCode,
		Message:    message,
		Hint:       optionalString(raw["hint"]),
		Path:       optionalString(raw["path"]),
		Constraint: optionalString(raw["constraint"]),
		Retryable:  optionalBool(raw["retryable"]),
		cause:      cause,
	}
	return result
}

func malformedDetail(code string, cause error) *Error {
	return &Error{
		Code:       code,
		Message:    "the PostgreSQL function kernel returned a malformed error detail",
		Constraint: stringPointer("kernel_error_detail"),
		Retryable:  false,
		cause:      cause,
	}
}

// jsonString reports whether value is a JSON string and returns its contents.
func jsonString(value json.RawMessage) (string, bool) {
	if len(value) == 0 || value[0] != '"' {
		return "", false
	}
	var decoded string
	if err := json.Unmarshal(value, &decoded); err != nil {
		return "", false
	}
	return decoded, true
}

// optionalString returns a pointer for JSON strings and nil for anything else
// (including missing and null), mirroring the TypeScript adapter.
func optionalString(value json.RawMessage) *string {
	decoded, ok := jsonString(value)
	if !ok {
		return nil
	}
	return &decoded
}

// optionalBool returns true only for the JSON literal true.
func optionalBool(value json.RawMessage) bool {
	return strings.TrimSpace(string(value)) == "true"
}

func stringPointer(value string) *string {
	return &value
}

func newError(code, message string, hint, path, constraint *string, retryable bool) *Error {
	return &Error{
		Code:       code,
		Message:    message,
		Hint:       hint,
		Path:       path,
		Constraint: constraint,
		Retryable:  retryable,
	}
}

func unsupportedError(constraint, message string) *Error {
	return newError(
		"unsupported",
		message,
		stringPointer("check capabilities() before relying on this operation"),
		nil,
		&constraint,
		false,
	)
}

func invalidInputError(message, constraint string) *Error {
	return newError("invalid_input", message, nil, nil, &constraint, false)
}

func notFoundError(path string) *Error {
	return newError(
		"not_found",
		"path not found: "+path,
		stringPointer("list the parent directory, then retry with the correct path"),
		&path,
		stringPointer("workspace_path"),
		false,
	)
}

func wrongKindError(message string) *Error {
	return newError(
		"wrong_kind",
		message,
		stringPointer("stat the path and use the matching operation"),
		nil,
		stringPointer("node_kind"),
		false,
	)
}

func internalError(message string) *Error {
	return newError(
		"internal",
		message,
		nil,
		nil,
		stringPointer("kernel_response"),
		false,
	)
}
