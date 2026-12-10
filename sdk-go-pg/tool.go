package holtfspg

import (
	"context"
	"encoding/json"
	"strings"
	"unicode/utf8"
)

// BashToolOptions configures the ready-to-wire Agent tool.
type BashToolOptions struct {
	Name            string
	Description     string
	MaxOutputChars  int
	MaxOutputTokens int
	ExtraPrompt     string
}

// BashToolResult is the normalized tool outcome.
type BashToolResult struct {
	ExitCode    int
	Stdout      string
	Stderr      string
	Truncated   bool
	WriteMode   WriteMode
	OutputChars int
}

// BashTool is a standard JSON-Schema tool wrapper around Bash.
type BashTool struct {
	bash           *Bash
	name           string
	description    string
	maxOutputChars int
	schema         map[string]any
}

var toolInputSchema = map[string]any{
	"type": "object",
	"properties": map[string]any{
		"command": map[string]any{
			"type": "string",
			"description": "Restricted shell source. Absolute workspace paths only; " +
				"writes are whole-file, append, soft-delete, or move.",
		},
	},
	"required":             []string{"command"},
	"additionalProperties": false,
}

// NewBashTool builds a tool over an existing Bash.
func NewBashTool(bash *Bash, options BashToolOptions) *BashTool {
	maxOutputChars := options.MaxOutputChars
	if maxOutputChars <= 0 {
		if options.MaxOutputTokens > 0 {
			maxOutputChars = options.MaxOutputTokens * 4
		} else {
			maxOutputChars = 16_000
		}
	}
	if maxOutputChars < 1 {
		maxOutputChars = 1
	}
	name := options.Name
	if name == "" {
		name = "holtfs_bash"
	}
	prompt := buildToolPrompt(bash, options.ExtraPrompt)
	description := prompt + "\n\nOutput budget: at most " + itoa(int64(maxOutputChars)) +
		" characters (~" + itoa(int64((maxOutputChars+3)/4)) + " tokens)."
	if options.Description != "" {
		description = options.Description + "\n\n" + prompt
	}
	return &BashTool{
		bash:           bash,
		name:           name,
		description:    description,
		maxOutputChars: maxOutputChars,
		schema:         toolInputSchema,
	}
}

// Name returns the tool name.
func (t *BashTool) Name() string { return t.name }

// Description returns the system prompt embedded in the tool description.
func (t *BashTool) Description() string { return t.description }

// InputSchema returns the standard JSON Schema object.
func (t *BashTool) InputSchema() map[string]any { return t.schema }

// InputSchemaJSON returns the JSON Schema as bytes.
func (t *BashTool) InputSchemaJSON() ([]byte, error) {
	return json.Marshal(t.schema)
}

// Execute runs one restricted command and applies the output budget.
func (t *BashTool) Execute(ctx context.Context, command string) BashToolResult {
	if command == "" {
		return BashToolResult{
			ExitCode:  1,
			Stderr:    invalidInputError("command must be a non-empty string", "tool_input").JSONLine(),
			WriteMode: t.bash.WriteMode(),
		}
	}
	result := t.bash.Execute(ctx, command)
	stdout := string(result.Stdout)
	stderr := result.Stderr
	truncated := result.Truncated
	marker := "\n[truncated: max_output_chars]\n"
	if utf8.RuneCountInString(stdout)+utf8.RuneCountInString(stderr) > t.maxOutputChars {
		truncated = true
		allowance := t.maxOutputChars - utf8.RuneCountInString(marker)
		if allowance < 0 {
			allowance = 0
		}
		if utf8.RuneCountInString(stderr) > allowance {
			stderr = safeRuneSlice(stderr, allowance)
		}
		stdoutBudget := allowance - utf8.RuneCountInString(stderr)
		if stdoutBudget < 0 {
			stdoutBudget = 0
		}
		stdout = safeRuneSlice(stdout, stdoutBudget)
		stderr += marker
	}
	return BashToolResult{
		ExitCode:    result.ExitCode,
		Stdout:      stdout,
		Stderr:      stderr,
		Truncated:   truncated,
		WriteMode:   result.WriteMode,
		OutputChars: utf8.RuneCountInString(stdout) + utf8.RuneCountInString(stderr),
	}
}

func safeRuneSlice(text string, limit int) string {
	if limit <= 0 {
		return ""
	}
	if utf8.RuneCountInString(text) <= limit {
		return text
	}
	runes := []rune(text)
	return string(runes[:limit])
}

func writeModeGuidance(mode WriteMode) string {
	switch mode {
	case WriteModeReadOnly:
		return "Write commands are DISABLED. Read, search, diff, log, and savepoint only."
	case WriteModeStaging:
		return "Writes are staged and invisible to other readers until the host commits the session. " +
			"Finish the turn with a coherent staged change set."
	default:
		return "Writes land immediately (or in the host transaction when the client came from WithTx). " +
			"Use a savepoint before risky multi-file edits."
	}
}

func buildToolPrompt(bash *Bash, extra string) string {
	commandLines := make([]string, 0)
	for _, command := range bash.Commands() {
		commandLines = append(commandLines, "- "+command.Name+": "+command.Description)
	}
	extraBlock := ""
	if trimmed := strings.TrimSpace(extra); trimmed != "" {
		extraBlock = "\nHost additions:\n" + trimmed + "\n"
	}
	lines := []string{
		"HoltFS workspace shell. Files live in PostgreSQL with an audit log; external bytes live in object storage.",
		"",
		"Write mode: " + string(bash.WriteMode()) + ". " + writeModeGuidance(bash.WriteMode()),
		"",
		"Hard rules:",
		"1. Only these writes exist: whole-file overwrite, append, soft delete (recoverable), move, mkdir, restore.",
		"2. Paths are workspace-absolute; `..`, `.`, NUL and control characters are rejected.",
		"3. Errors are one JSON object with code/message/hint/path/constraint/retryable. Read `code`, follow `hint`; retry only when `retryable` is true.",
		"4. `rm` is a soft delete; `restore` brings it back. `undo` appends history instead of rewriting it.",
		"5. No external process, no command substitution, no `$VAR` expansion, no stderr/stdin redirection. Only `echo > path` and `echo >> path`.",
		"",
		"Commands:",
		strings.Join(commandLines, "\n"),
		extraBlock,
		"Self-healing mnemonic: not_found → list the parent; already_exists → pick another name; conflict → re-read before retrying; unsupported → change the operation, not the retry.",
	}
	return strings.Join(lines, "\n")
}
