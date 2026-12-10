package holtfspg

import (
	"context"
	"encoding/json"
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// WriteMode selects where Bash writes land.
type WriteMode string

const (
	// WriteModeDirect writes immediately (or in the host transaction).
	WriteModeDirect WriteMode = "direct"
	// WriteModeStaging collects writes in a session that is invisible to other
	// readers until committed.
	WriteModeStaging WriteMode = "staging"
	// WriteModeReadOnly rejects every write command.
	WriteModeReadOnly WriteMode = "readonly"
)

// CommandResult is the outcome of a registered command handler.
type CommandResult struct {
	Stdout   []byte
	Stderr   string
	ExitCode *int
}

// CommandOutput builds a successful string result.
func CommandOutput(stdout string) CommandResult {
	return CommandResult{Stdout: []byte(stdout)}
}

// CommandContext is handed to host-registered commands.
type CommandContext struct {
	Args      []string
	Stdin     []byte
	Client    *Client
	WriteMode WriteMode
}

// CommandHandler implements one host-registered business command.
type CommandHandler func(ctx context.Context, command CommandContext) (CommandResult, error)

// CustomCommand is one registered command.
type CustomCommand struct {
	Description string
	Handler     CommandHandler
}

// CommandInfo describes a command for prompts and tool schemas.
type CommandInfo struct {
	Name        string
	Description string
}

// BashOptions configures a Bash instance.
type BashOptions struct {
	WriteMode      WriteMode
	MaxOutputBytes int64
}

// BashResult is the outcome of one restricted shell source.
type BashResult struct {
	ExitCode  int
	Stdout    []byte
	Stderr    string
	Truncated bool
	WriteMode WriteMode
}

// bashBackend is the subset of the L1 client the virtual shell relies on.
type bashBackend interface {
	Capabilities() Capabilities
	Stat(ctx context.Context, path string) (*NodeStat, error)
	List(ctx context.Context, path string) ([]NodeEntry, error)
	Find(ctx context.Context, under, glob string) ([]NodeEntry, error)
	Grep(ctx context.Context, pattern, under string, options GrepOptions) ([]GrepHit, error)
	Read(ctx context.Context, path string) (*FileContent, error)
	Write(ctx context.Context, path string, data []byte, options WriteOptions) (*Node, error)
	Edit(ctx context.Context, path, oldText, newText string, options WriteOptions) (*Node, error)
	Mkdir(ctx context.Context, path string, parents bool, options WriteOptions) (*Node, error)
	Move(ctx context.Context, source, destination string, options WriteOptions) (*Node, error)
	Remove(ctx context.Context, path string, recursive bool, options WriteOptions) (int64, error)
	Restore(ctx context.Context, path string, options WriteOptions) error
	Log(ctx context.Context, path string, limit int64) ([]OpEntry, error)
	Undo(ctx context.Context, path, toRevisionID string, options WriteOptions) (*Revision, error)
	Savepoint(ctx context.Context) (*Savepoint, error)
	UndoTo(ctx context.Context, savepoint Savepoint, options UndoToOptions) (*UndoReport, error)
	ReadURL(ctx context.Context, path string, ttlSec int64) (string, error)
	ReadRevisionContent(ctx context.Context, revisionID string) ([]byte, error)
	Stage(ctx context.Context, ttlMs int64, idempotencyKey string) (*StagingSession, error)
	stagingWrite(ctx context.Context, sessionID, path string, data []byte, options WriteOptions) (*StagedOpRecord, error)
	stagingEdit(ctx context.Context, sessionID, path, oldText, newText string, options WriteOptions) (*StagedOpRecord, error)
	stagingMkdir(ctx context.Context, sessionID, path string, parents bool) (*StagedOpRecord, error)
	stagingMove(ctx context.Context, sessionID, source, destination string) (*StagedOpRecord, error)
	stagingRemove(ctx context.Context, sessionID, path string, recursive bool) (*StagedOpRecord, error)
	stagingRestore(ctx context.Context, sessionID, path string) (*StagedOpRecord, error)
	stagingInfo(ctx context.Context, sessionID string) (*StagingSessionInfo, error)
	stagingCommit(ctx context.Context, sessionID string, options WriteOptions) (*StagedCommit, error)
	stagingAbort(ctx context.Context, sessionID string) error
}

var builtinOrder = []string{
	"ls", "tree", "stat", "find", "cat", "head", "tail", "wc", "url", "grep",
	"echo", "mkdir", "mv", "cp", "rm", "restore", "log", "undo", "edit", "diff", "savepoint",
}

var builtinDescriptions = map[string]string{
	"ls":        "list a directory (-l long, -R recursive)",
	"tree":      "print the subtree under a path",
	"stat":      "show type/size/mime/revision for one path",
	"find":      "find entries by basename glob (-name, -type f|d)",
	"cat":       "print file contents",
	"head":      "print the first lines (-n N)",
	"tail":      "print the last lines (-n N)",
	"wc":        "count lines/words/bytes (-l, -w, -c)",
	"url":       "presigned GET URL for external content (--ttl SEC)",
	"grep":      "substring search (-r, -n, -i); reads stdin in a pipeline",
	"echo":      "print text; `> path` overwrites and `>> path` appends",
	"mkdir":     "create a directory (-p parents)",
	"mv":        "move or rename",
	"cp":        "copy one file's content",
	"rm":        "soft-delete (-r recursive; recoverable with restore)",
	"restore":   "restore a soft-deleted node",
	"log":       "read the operation log (--last N)",
	"undo":      "undo one file to a revision id",
	"edit":      "replace one exact text fragment in a file",
	"diff":      "unified line diff (two paths or --rev A B one path)",
	"savepoint": "print a session savepoint token",
}

var reservedNames = func() map[string]struct{} {
	reserved := make(map[string]struct{})
	for _, name := range builtinOrder {
		reserved[name] = struct{}{}
	}
	for _, name := range []string{
		"if", "for", "while", "until", "do", "done", "then", "fi", "case", "esac",
		"function", "select", "time",
	} {
		reserved[name] = struct{}{}
	}
	return reserved
}()

var writeCommands = map[string]struct{}{
	"mkdir": {}, "mv": {}, "cp": {}, "rm": {}, "restore": {}, "edit": {}, "undo": {},
}

type shellRedirect struct {
	path   string
	append bool
}

type shellStage struct {
	argv     []string
	redirect *shellRedirect
}

type shellConnector string

const (
	connectorNone shellConnector = ""
	connectorSeq  shellConnector = ";"
	connectorAnd  shellConnector = "&&"
	connectorOr   shellConnector = "||"
)

type shellJob struct {
	stages []shellStage
	next   shellConnector
}

func syntaxRefusal(message, hint string) *Error {
	return newError("unsupported_syntax", message, &hint, nil, stringPointer("shell_syntax"), false)
}

func shellErrorLine(err *Error) string {
	if err == nil {
		return "{}\n"
	}
	return err.JSONLine()
}

func asHoltFsError(err error) *Error {
	if err == nil {
		return nil
	}
	if fsErr, ok := AsError(err); ok {
		return fsErr
	}
	return MapPgError("bash", err)
}

type shellToken struct {
	kind  string
	value string
}

func tokenizeShell(source string) ([]shellToken, error) {
	tokens := make([]shellToken, 0)
	current := strings.Builder{}
	inWord := false
	index := 0
	pushWord := func() {
		if inWord {
			tokens = append(tokens, shellToken{kind: "word", value: current.String()})
			current.Reset()
			inWord = false
		}
	}
	pushOp := func(value string) {
		pushWord()
		tokens = append(tokens, shellToken{kind: "op", value: value})
	}

	for index < len(source) {
		ch := source[index]
		next := byte(0)
		if index+1 < len(source) {
			next = source[index+1]
		}
		switch {
		case ch == ' ' || ch == '\t':
			pushWord()
			index++
		case ch == '\n':
			pushOp(";")
			index++
		case ch == '\'':
			inWord = true
			index++
			closed := false
			for index < len(source) {
				inner := source[index]
				if inner == '\'' {
					closed = true
					index++
					break
				}
				current.WriteByte(inner)
				index++
			}
			if !closed {
				return nil, syntaxRefusal("unterminated single quote", "close the quoted string")
			}
		case ch == '"':
			inWord = true
			index++
			closed := false
			for index < len(source) {
				inner := source[index]
				if inner == '"' {
					closed = true
					index++
					break
				}
				if inner == '$' || inner == '`' {
					return nil, syntaxRefusal(
						"parameter and command expansion are outside the restricted grammar",
						"write the literal value instead of `$VAR` or backticks",
					)
				}
				if inner == '\\' {
					if index+1 >= len(source) {
						current.WriteByte(inner)
						index++
						continue
					}
					escaped := source[index+1]
					if escaped == '"' || escaped == '\\' || escaped == '$' || escaped == '`' {
						current.WriteByte(escaped)
						index += 2
						continue
					}
					current.WriteByte(inner)
					index++
					continue
				}
				current.WriteByte(inner)
				index++
			}
			if !closed {
				return nil, syntaxRefusal("unterminated double quote", "close the quoted string")
			}
		case ch == '\\':
			if index+1 >= len(source) {
				return nil, syntaxRefusal("trailing backslash", "remove the trailing escape")
			}
			current.WriteByte(source[index+1])
			inWord = true
			index += 2
		case ch == '&' && next == '&':
			pushOp("&&")
			index += 2
		case ch == '|' && next == '|':
			pushOp("||")
			index += 2
		case ch == '|':
			pushOp("|")
			index++
		case ch == ';':
			pushOp(";")
			index++
		case ch == '>' && next == '>':
			pushOp(">>")
			index += 2
		case ch == '>':
			pushOp(">")
			index++
		case ch == '$' || ch == '`':
			return nil, syntaxRefusal(
				"parameter and command expansion are outside the restricted grammar",
				"write literal text; `$VAR`, `$(...)` and backticks are rejected",
			)
		case ch == '&':
			return nil, syntaxRefusal(
				"background execution is not supported",
				"run commands sequentially with `;`",
			)
		case ch == '<' || ch == '(' || ch == ')' || ch == '{' || ch == '}':
			return nil, syntaxRefusal(
				fmt.Sprintf("the character `%c` is outside the restricted grammar", ch),
				"use quoting, `;`, `&&`, `||`, `|`, and echo-only `>`/`>>`",
			)
		case ch == '2' && next == '>':
			return nil, syntaxRefusal(
				"stderr redirection is not supported",
				"remove `2>`; errors always go to the structured stderr channel",
			)
		default:
			current.WriteByte(ch)
			inWord = true
			index++
		}
	}
	pushWord()
	return tokens, nil
}

func parseShell(source string) ([]shellJob, error) {
	tokens, err := tokenizeShell(source)
	if err != nil {
		return nil, err
	}
	jobs := make([]shellJob, 0)
	stages := make([]shellStage, 0)
	argv := make([]string, 0)
	var redirect *shellRedirect

	finishStage := func() error {
		if len(argv) == 0 && redirect == nil {
			return nil
		}
		if len(argv) == 0 {
			return syntaxRefusal("redirect without a command", "redirect only `echo` output")
		}
		if redirect != nil && argv[0] != "echo" {
			return syntaxRefusal(
				"only `echo` supports `>` / `>>` redirection",
				"use `write`-style shell commands or the SDK for other mutations",
			)
		}
		stage := shellStage{argv: append([]string(nil), argv...), redirect: redirect}
		stages = append(stages, stage)
		argv = make([]string, 0)
		redirect = nil
		return nil
	}
	finishJob := func(next shellConnector) error {
		if err := finishStage(); err != nil {
			return err
		}
		if len(stages) == 0 {
			if next == connectorNone {
				return nil
			}
			return syntaxRefusal("empty command", "remove the empty command")
		}
		jobs = append(jobs, shellJob{stages: stages, next: next})
		stages = make([]shellStage, 0)
		return nil
	}

	for index := 0; index < len(tokens); index++ {
		token := tokens[index]
		if token.kind == "word" {
			if len(argv) == 0 {
				if _, reserved := reservedNames[token.value]; reserved {
					if _, builtin := builtinDescriptions[token.value]; !builtin {
						return nil, syntaxRefusal(
							fmt.Sprintf("compound/control keyword `%s` is not supported", token.value),
							"use simple commands joined with `;`, `&&`, `||`, and `|`",
						)
					}
				}
			}
			argv = append(argv, token.value)
			continue
		}
		switch token.value {
		case "|":
			if err := finishStage(); err != nil {
				return nil, err
			}
		case ";":
			if err := finishJob(connectorSeq); err != nil {
				return nil, err
			}
		case "&&":
			if err := finishJob(connectorAnd); err != nil {
				return nil, err
			}
		case "||":
			if err := finishJob(connectorOr); err != nil {
				return nil, err
			}
		case ">", ">>":
			if redirect != nil {
				return nil, syntaxRefusal("multiple redirects are not supported", "use one redirect")
			}
			if index+1 >= len(tokens) || tokens[index+1].kind != "word" {
				return nil, syntaxRefusal("redirect is missing a path", "add an absolute path")
			}
			redirect = &shellRedirect{path: tokens[index+1].value, append: token.value == ">>"}
			index++
		default:
			return nil, syntaxRefusal("unsupported operator `"+token.value+"`", "use the restricted grammar")
		}
	}
	if err := finishJob(connectorNone); err != nil {
		return nil, err
	}
	return jobs, nil
}

func shellHasWrite(jobs []shellJob) bool {
	for _, job := range jobs {
		for _, stage := range job.stages {
			name := ""
			if len(stage.argv) > 0 {
				name = stage.argv[0]
			}
			if stage.redirect != nil {
				return true
			}
			if _, ok := writeCommands[name]; ok {
				return true
			}
		}
	}
	return false
}

func isWriteStage(stage shellStage) bool {
	if stage.redirect != nil {
		return true
	}
	if len(stage.argv) == 0 {
		return false
	}
	_, ok := writeCommands[stage.argv[0]]
	return ok
}

func parseFlags(args []string, allowed map[byte]struct{}, command string) (map[byte]struct{}, []string, error) {
	flags := make(map[byte]struct{})
	rest := make([]string, 0, len(args))
	options := true
	for _, argument := range args {
		if options && argument == "--" {
			options = false
		} else if options && strings.HasPrefix(argument, "-") && argument != "-" {
			letters := argument[1:]
			if letters == "" {
				return nil, nil, argumentError(command, "unknown option `-`")
			}
			for index := 0; index < len(letters); index++ {
				letter := letters[index]
				if _, ok := allowed[letter]; !ok {
					return nil, nil, argumentError(command, "unknown option `-"+string(letter)+"`")
				}
				flags[letter] = struct{}{}
			}
		} else {
			rest = append(rest, argument)
		}
	}
	return flags, rest, nil
}

func argumentError(command, message string) *Error {
	return newError("invalid_input", command+": "+message, nil, nil, stringPointer("shell_argument"), false)
}

func splitLines(text string) []string {
	if text == "" {
		return nil
	}
	lines := strings.Split(text, "\n")
	if len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	return lines
}

type unifiedLine struct {
	kind string
	text string
}

func unifiedDiff(leftLabel string, left []string, rightLabel string, right []string) string {
	pairs := lineDiff(left, right)
	out := []string{"--- " + leftLabel, "+++ " + rightLabel}
	type hunk struct {
		startLeft  int
		startRight int
		lines      []unifiedLine
	}
	hunks := make([]hunk, 0)
	context := make([]unifiedLine, 0)
	leftLine := 0
	rightLine := 0
	var current *hunk
	flush := func() {
		if current != nil {
			hunks = append(hunks, *current)
			current = nil
		}
	}
	for _, pair := range pairs {
		switch pair.kind {
		case "delete":
			if current == nil {
				current = &hunk{
					startLeft:  maxInt(1, leftLine-len(context)),
					startRight: maxInt(1, rightLine-len(context)),
					lines:      append([]unifiedLine(nil), context...),
				}
			} else {
				current.lines = append(current.lines, context...)
			}
			context = context[:0]
			current.lines = append(current.lines, pair)
			leftLine++
		case "insert":
			if current == nil {
				current = &hunk{
					startLeft:  maxInt(1, leftLine-len(context)),
					startRight: maxInt(1, rightLine-len(context)),
					lines:      append([]unifiedLine(nil), context...),
				}
			} else {
				current.lines = append(current.lines, context...)
			}
			context = context[:0]
			current.lines = append(current.lines, pair)
			rightLine++
		default:
			context = append(context, pair)
			leftLine++
			rightLine++
			if len(context) > 6 {
				first := context[0]
				if current != nil {
					current.lines = append(current.lines, first)
				}
				flush()
				context = append([]unifiedLine(nil), context[1:]...)
			}
		}
	}
	if current != nil {
		limit := 3
		if len(context) < limit {
			limit = len(context)
		}
		current.lines = append(current.lines, context[:limit]...)
	}
	flush()
	for _, hunk := range hunks {
		leftCount := 0
		rightCount := 0
		for _, line := range hunk.lines {
			if line.kind != "insert" {
				leftCount++
			}
			if line.kind != "delete" {
				rightCount++
			}
		}
		out = append(out, fmt.Sprintf("@@ -%d,%d +%d,%d @@", hunk.startLeft, leftCount, hunk.startRight, rightCount))
		for _, line := range hunk.lines {
			prefix := " "
			if line.kind == "delete" {
				prefix = "-"
			} else if line.kind == "insert" {
				prefix = "+"
			}
			out = append(out, prefix+line.text)
		}
	}
	if len(out) == 2 {
		return ""
	}
	return strings.Join(out, "\n") + "\n"
}

func lineDiff(left, right []string) []unifiedLine {
	if int64(len(left))*int64(len(right)) > 4_000_000 {
		out := make([]unifiedLine, 0, len(left)+len(right))
		for _, text := range left {
			out = append(out, unifiedLine{kind: "delete", text: text})
		}
		for _, text := range right {
			out = append(out, unifiedLine{kind: "insert", text: text})
		}
		return out
	}
	rows := len(left) + 1
	columns := len(right) + 1
	table := make([]uint32, rows*columns)
	for i := len(left) - 1; i >= 0; i-- {
		for j := len(right) - 1; j >= 0; j-- {
			cell := i*columns + j
			if left[i] == right[j] {
				table[cell] = table[(i+1)*columns+(j+1)] + 1
			} else {
				table[cell] = maxUint32(table[(i+1)*columns+j], table[i*columns+(j+1)])
			}
		}
	}
	out := make([]unifiedLine, 0, len(left)+len(right))
	i, j := 0, 0
	for i < len(left) && j < len(right) {
		if left[i] == right[j] {
			out = append(out, unifiedLine{kind: "equal", text: left[i]})
			i++
			j++
		} else if table[(i+1)*columns+j] >= table[i*columns+(j+1)] {
			out = append(out, unifiedLine{kind: "delete", text: left[i]})
			i++
		} else {
			out = append(out, unifiedLine{kind: "insert", text: right[j]})
			j++
		}
	}
	for i < len(left) {
		out = append(out, unifiedLine{kind: "delete", text: left[i]})
		i++
	}
	for j < len(right) {
		out = append(out, unifiedLine{kind: "insert", text: right[j]})
		j++
	}
	return out
}

func maxInt(left, right int) int {
	if left > right {
		return left
	}
	return right
}

func maxUint32(left, right uint32) uint32 {
	if left > right {
		return left
	}
	return right
}

// Bash is a programmable virtual shell bound to one HoltFS client.
type Bash struct {
	backend        bashBackend
	client         *Client
	writeMode      WriteMode
	maxOutputBytes int64
	custom         map[string]CustomCommand
	customOrder    []string
	shadow         map[string][]byte
	session        *StagingSession
}

// NewBash builds a virtual shell.
func NewBash(client *Client, options BashOptions) *Bash {
	return newBash(client, client, options)
}

func newBash(backend bashBackend, client *Client, options BashOptions) *Bash {
	mode := options.WriteMode
	if mode == "" {
		mode = WriteModeDirect
	}
	maxOutput := options.MaxOutputBytes
	if maxOutput <= 0 {
		maxOutput = 16 * 1024 * 1024
	}
	return &Bash{
		backend:        backend,
		client:         client,
		writeMode:      mode,
		maxOutputBytes: maxOutput,
		custom:         make(map[string]CustomCommand),
		shadow:         make(map[string][]byte),
	}
}

// WriteMode returns the effective write mode.
func (b *Bash) WriteMode() WriteMode { return b.writeMode }

// Client returns the underlying L1 client, when the shell was built from one.
func (b *Bash) Client() *Client { return b.client }

// Commands returns command names and descriptions, including host-registered
// commands.
func (b *Bash) Commands() []CommandInfo {
	commands := make([]CommandInfo, 0, len(builtinOrder)+len(b.custom))
	for _, name := range builtinOrder {
		commands = append(commands, CommandInfo{Name: name, Description: builtinDescriptions[name]})
	}
	customNames := append([]string(nil), b.customOrder...)
	sort.Strings(customNames)
	for _, name := range customNames {
		commands = append(commands, CommandInfo{Name: name, Description: b.custom[name].Description})
	}
	return commands
}

// RegisterCommand registers a host business command that participates in `;`,
// `&&`, `||`, and `|`.
func (b *Bash) RegisterCommand(name, description string, handler CommandHandler) error {
	if !validCommandName(name) {
		return argumentError("RegisterCommand", "invalid command name "+strconv.Quote(name))
	}
	if _, reserved := reservedNames[name]; reserved {
		return argumentError("RegisterCommand", "`"+name+"` is a reserved/builtin command")
	}
	if _, exists := b.custom[name]; exists {
		return argumentError("RegisterCommand", "`"+name+"` is already registered")
	}
	b.custom[name] = CustomCommand{Description: description, Handler: handler}
	b.customOrder = append(b.customOrder, name)
	return nil
}

func validCommandName(name string) bool {
	if name == "" {
		return false
	}
	for index := 0; index < len(name); index++ {
		ch := name[index]
		valid := ch == '_' ||
			(ch >= 'A' && ch <= 'Z') || (ch >= 'a' && ch <= 'z') ||
			(index > 0 && (ch == '-' || (ch >= '0' && ch <= '9')))
		if !valid {
			return false
		}
	}
	return true
}

// StagingID returns the current staging session id, if any.
func (b *Bash) StagingID() string {
	if b.session == nil {
		return ""
	}
	return b.session.ID()
}

// StagingInfo returns the current staging session snapshot.
func (b *Bash) StagingInfo(ctx context.Context) (*StagingSessionInfo, error) {
	if b.session == nil {
		return nil, argumentError("StagingInfo", "no staging session has been opened")
	}
	return b.backend.stagingInfo(ctx, b.session.ID())
}

// CommitStaging commits and closes the current staging session.
func (b *Bash) CommitStaging(ctx context.Context, options WriteOptions) (*StagedCommit, error) {
	if b.session == nil {
		return nil, argumentError("CommitStaging", "no staging session has been opened")
	}
	result, err := b.backend.stagingCommit(ctx, b.session.ID(), options)
	if err != nil {
		return nil, err
	}
	b.session = nil
	b.shadow = make(map[string][]byte)
	return result, nil
}

// AbortStaging aborts the current staging session.
func (b *Bash) AbortStaging(ctx context.Context) error {
	if b.session == nil {
		return nil
	}
	if err := b.backend.stagingAbort(ctx, b.session.ID()); err != nil {
		return err
	}
	b.session = nil
	b.shadow = make(map[string][]byte)
	return nil
}

// Execute runs one restricted shell source.
func (b *Bash) Execute(ctx context.Context, source string) BashResult {
	switch b.writeMode {
	case WriteModeDirect, WriteModeStaging, WriteModeReadOnly:
	default:
		return b.failure(invalidInputError("unknown write mode: "+string(b.writeMode), "write_mode"))
	}
	jobs, err := parseShell(source)
	if err != nil {
		return b.failure(asHoltFsError(err))
	}
	if b.writeMode == WriteModeReadOnly && shellHasWrite(jobs) {
		return b.failure(newError(
			"unsupported",
			"write commands are disabled in readonly mode",
			stringPointer("construct the bash with write mode `direct` or `staging` to allow writes"),
			nil,
			stringPointer("write_mode_readonly"),
			false,
		))
	}
	status := 0
	lastStdout := []byte{}
	lastConnector := connectorSeq
	stderrParts := make([]string, 0)
	first := true
	for _, job := range jobs {
		shouldRun := first ||
			lastConnector == connectorSeq ||
			(lastConnector == connectorAnd && status == 0) ||
			(lastConnector == connectorOr && status != 0)
		first = false
		lastConnector = job.next
		if lastConnector == connectorNone {
			lastConnector = connectorSeq
		}
		if !shouldRun {
			continue
		}
		pipelineInput := []byte{}
		for _, stage := range job.stages {
			outcome := b.runStage(ctx, stage, pipelineInput)
			pipelineInput = outcome.stdout
			if outcome.stderr != "" {
				stderrParts = append(stderrParts, outcome.stderr)
			}
			if outcome.exitCode != nil {
				status = *outcome.exitCode
			} else if outcome.stderr != "" {
				status = 1
			} else {
				status = 0
			}
		}
		lastStdout = pipelineInput
	}
	stdout := lastStdout
	truncated := false
	if int64(len(stdout)) > b.maxOutputBytes {
		stdout = stdout[:b.maxOutputBytes]
		truncated = true
	}
	return BashResult{
		ExitCode:  status,
		Stdout:    stdout,
		Stderr:    strings.Join(stderrParts, ""),
		Truncated: truncated,
		WriteMode: b.writeMode,
	}
}

func (b *Bash) failure(err *Error) BashResult {
	return BashResult{
		ExitCode:  1,
		Stdout:    []byte{},
		Stderr:    shellErrorLine(err),
		Truncated: false,
		WriteMode: b.writeMode,
	}
}

type stageOutcome struct {
	stdout   []byte
	stderr   string
	exitCode *int
}

func intPointer(value int) *int { return &value }

func (b *Bash) runStage(ctx context.Context, stage shellStage, stdin []byte) stageOutcome {
	outcome, err := b.dispatch(ctx, stage, stdin)
	if err != nil {
		return stageOutcome{stdout: []byte{}, stderr: shellErrorLine(asHoltFsError(err)), exitCode: intPointer(1)}
	}
	return stageOutcome{stdout: outcome.Stdout, stderr: outcome.Stderr, exitCode: outcome.ExitCode}
}

func (b *Bash) dispatch(ctx context.Context, stage shellStage, stdin []byte) (CommandResult, error) {
	name := ""
	if len(stage.argv) > 0 {
		name = stage.argv[0]
	}
	args := stage.argv[1:]
	if b.writeMode == WriteModeStaging && isWriteStage(stage) {
		if err := b.ensureSession(ctx); err != nil {
			return CommandResult{}, err
		}
	}
	switch name {
	case "ls":
		return b.ls(ctx, args)
	case "tree":
		return b.tree(ctx, args)
	case "stat":
		return b.stat(ctx, args)
	case "find":
		return b.find(ctx, args)
	case "cat":
		return b.cat(ctx, args, stdin)
	case "head":
		return b.headTail(ctx, args, stdin, "head")
	case "tail":
		return b.headTail(ctx, args, stdin, "tail")
	case "wc":
		return b.wc(ctx, args, stdin)
	case "url":
		return b.url(ctx, args)
	case "grep":
		return b.grep(ctx, args, stdin)
	case "echo":
		return b.echo(ctx, stage)
	case "mkdir":
		return b.mkdir(ctx, args)
	case "mv":
		return b.mv(ctx, args)
	case "cp":
		return b.cp(ctx, args)
	case "rm":
		return b.rm(ctx, args)
	case "restore":
		return b.restore(ctx, args)
	case "log":
		return b.log(ctx, args)
	case "undo":
		return b.undo(ctx, args)
	case "edit":
		return b.edit(ctx, args)
	case "diff":
		return b.diff(ctx, args)
	case "savepoint":
		return b.savepoint(ctx)
	default:
		custom, ok := b.custom[name]
		if !ok {
			return CommandResult{}, newError(
				"unsupported",
				"unknown command: "+name,
				stringPointer("run a documented command; external programs are never executed"),
				nil,
				stringPointer("shell_command"),
				false,
			)
		}
		commandContext := CommandContext{Args: args, Stdin: stdin, Client: b.client, WriteMode: b.writeMode}
		return custom.Handler(ctx, commandContext)
	}
}

func (b *Bash) ensureSession(ctx context.Context) error {
	if b.session != nil {
		return nil
	}
	session, err := b.backend.Stage(ctx, 30*60*1000, "")
	if err != nil {
		return err
	}
	b.session = session
	return nil
}

func (b *Bash) sessionOrError(command string) (*StagingSession, error) {
	if b.session == nil {
		return nil, argumentError(command, "no staging session has been opened")
	}
	return b.session, nil
}

func (b *Bash) write(ctx context.Context, path string, data []byte) error {
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return err
		}
		_, err = b.backend.stagingWrite(ctx, session.ID(), path, data, WriteOptions{})
		return err
	}
	_, err := b.backend.Write(ctx, path, data, WriteOptions{})
	return err
}

func (b *Bash) move(ctx context.Context, source, destination string) error {
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return err
		}
		_, err = b.backend.stagingMove(ctx, session.ID(), source, destination)
		return err
	}
	_, err := b.backend.Move(ctx, source, destination, WriteOptions{})
	return err
}

func (b *Bash) remove(ctx context.Context, path string, recursive bool) error {
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return err
		}
		_, err = b.backend.stagingRemove(ctx, session.ID(), path, recursive)
		return err
	}
	_, err := b.backend.Remove(ctx, path, recursive, WriteOptions{})
	return err
}

func (b *Bash) restorePath(ctx context.Context, path string) error {
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return err
		}
		_, err = b.backend.stagingRestore(ctx, session.ID(), path)
		return err
	}
	return b.backend.Restore(ctx, path, WriteOptions{})
}

func (b *Bash) effectiveRead(ctx context.Context, path string) ([]byte, error) {
	if shadowed, ok := b.shadow[path]; ok {
		return shadowed, nil
	}
	content, err := b.backend.Read(ctx, path)
	if err != nil {
		return nil, err
	}
	return content.Data, nil
}

func (b *Bash) readMaybe(ctx context.Context, path string) ([]byte, error) {
	if shadowed, ok := b.shadow[path]; ok {
		return shadowed, nil
	}
	content, err := b.backend.Read(ctx, path)
	if err != nil {
		if fsErr, ok := AsError(err); ok && fsErr.Code == "not_found" {
			return nil, nil
		}
		return nil, err
	}
	return content.Data, nil
}

func (b *Bash) committedReadMaybe(ctx context.Context, path string) ([]byte, error) {
	content, err := b.backend.Read(ctx, path)
	if err != nil {
		if fsErr, ok := AsError(err); ok && fsErr.Code == "not_found" {
			return nil, nil
		}
		return nil, err
	}
	return content.Data, nil
}

func (b *Bash) ls(ctx context.Context, args []string) (CommandResult, error) {
	flags, rest, err := parseFlags(args, map[byte]struct{}{'l': {}, 'R': {}}, "ls")
	if err != nil {
		return CommandResult{}, err
	}
	if len(rest) > 1 {
		return CommandResult{}, argumentError("ls", "accepts at most one path")
	}
	path := "/"
	if len(rest) == 1 {
		path = rest[0]
	}
	path, err = ValidateWorkspacePath(path)
	if err != nil {
		return CommandResult{}, err
	}
	var entries []NodeEntry
	if _, recursive := flags['R']; recursive {
		all, findErr := b.backend.Find(ctx, path, "*")
		if findErr != nil {
			return CommandResult{}, findErr
		}
		for _, entry := range all {
			if entry.Path != path {
				entries = append(entries, entry)
			}
		}
	} else {
		entries, err = b.backend.List(ctx, path)
		if err != nil {
			return CommandResult{}, err
		}
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].Path < entries[j].Path })
	var builder strings.Builder
	for _, entry := range entries {
		_, long := flags['l']
		_, recursive := flags['R']
		switch {
		case long:
			stat, statErr := b.backend.Stat(ctx, entry.Path)
			if statErr != nil {
				return CommandResult{}, statErr
			}
			letter := "-"
			if entry.Node.Kind == NodeKindDirectory {
				letter = "d"
			}
			fmt.Fprintf(&builder, "%s\t%d\t%s\t%s\n", letter, stat.SizeBytes, entry.Node.ModifiedAt, entry.Path)
		case recursive:
			builder.WriteString(entry.Path + "\n")
		default:
			builder.WriteString(entry.Node.Name + "\n")
		}
	}
	return CommandResult{Stdout: []byte(builder.String())}, nil
}

func (b *Bash) tree(ctx context.Context, args []string) (CommandResult, error) {
	raw := "/"
	if len(args) > 0 {
		raw = args[0]
	}
	if raw == "--" && len(args) > 1 {
		raw = args[1]
	}
	path, err := ValidateWorkspacePath(raw)
	if err != nil {
		return CommandResult{}, err
	}
	all, err := b.backend.Find(ctx, path, "*")
	if err != nil {
		return CommandResult{}, err
	}
	entries := make([]NodeEntry, 0, len(all))
	for _, entry := range all {
		if entry.Path != path {
			entries = append(entries, entry)
		}
	}
	baseDepth := 0
	if path != "/" {
		baseDepth = len(strings.Split(path, "/")) - 1
	}
	sort.Slice(entries, func(i, j int) bool { return entries[i].Path < entries[j].Path })
	var builder strings.Builder
	builder.WriteString(path + "\n")
	for _, entry := range entries {
		depth := len(strings.Split(entry.Path, "/")) - 1 - baseDepth - 1
		if depth < 0 {
			depth = 0
		}
		suffix := ""
		if entry.Node.Kind == NodeKindDirectory {
			suffix = "/"
		}
		builder.WriteString(strings.Repeat("  ", depth) + entry.Node.Name + suffix + "\n")
	}
	return CommandResult{Stdout: []byte(builder.String())}, nil
}

func (b *Bash) stat(ctx context.Context, args []string) (CommandResult, error) {
	paths := args
	if len(paths) > 0 && paths[0] == "--" {
		paths = paths[1:]
	}
	if len(paths) != 1 {
		return CommandResult{}, argumentError("stat", "expects exactly one path")
	}
	path, err := ValidateWorkspacePath(paths[0])
	if err != nil {
		return CommandResult{}, err
	}
	stat, err := b.backend.Stat(ctx, path)
	if err != nil {
		return CommandResult{}, err
	}
	mime := stat.MimeType
	if mime == "" {
		mime = "-"
	}
	revision := "-"
	if stat.CurrentRevisionID != nil {
		revision = *stat.CurrentRevisionID
	}
	output := fmt.Sprintf(
		"type=%s\tsize=%d\tmodified=%s\tmime=%s\trevision=%s\tpath=%s\n",
		stat.Node.Kind,
		stat.SizeBytes,
		stat.Node.ModifiedAt,
		mime,
		revision,
		stat.Path,
	)
	return CommandResult{Stdout: []byte(output)}, nil
}

func (b *Bash) find(ctx context.Context, args []string) (CommandResult, error) {
	path := "/"
	glob := "*"
	var kind NodeKind
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch argument {
		case "-name":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("find", "-name expects a glob")
			}
			glob = args[index+1]
			index++
		case "-type":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("find", "-type expects f or d")
			}
			value := args[index+1]
			if value != "f" && value != "d" {
				return CommandResult{}, argumentError("find", "-type expects f or d")
			}
			if value == "f" {
				kind = NodeKindFile
			} else {
				kind = NodeKindDirectory
			}
			index++
		case "--":
		default:
			if strings.HasPrefix(argument, "-") {
				return CommandResult{}, argumentError("find", "unknown option `"+argument+"`")
			}
			path = argument
		}
	}
	validated, err := ValidateWorkspacePath(path)
	if err != nil {
		return CommandResult{}, err
	}
	entries, err := b.backend.Find(ctx, validated, glob)
	if err != nil {
		return CommandResult{}, err
	}
	filtered := make([]NodeEntry, 0, len(entries))
	for _, entry := range entries {
		if kind == "" || entry.Node.Kind == kind {
			filtered = append(filtered, entry)
		}
	}
	sort.Slice(filtered, func(i, j int) bool { return filtered[i].Path < filtered[j].Path })
	var builder strings.Builder
	for _, entry := range filtered {
		builder.WriteString(entry.Path + "\n")
	}
	return CommandResult{Stdout: []byte(builder.String())}, nil
}

func (b *Bash) cat(ctx context.Context, args []string, stdin []byte) (CommandResult, error) {
	paths := args
	if len(paths) > 0 && paths[0] == "--" {
		paths = paths[1:]
	}
	if len(paths) == 0 {
		return CommandResult{Stdout: stdin}, nil
	}
	chunks := make([]byte, 0)
	for _, raw := range paths {
		path, err := ValidateWorkspacePath(raw)
		if err != nil {
			return CommandResult{}, err
		}
		data, err := b.effectiveRead(ctx, path)
		if err != nil {
			return CommandResult{}, err
		}
		chunks = append(chunks, data...)
	}
	return CommandResult{Stdout: chunks}, nil
}

func (b *Bash) headTail(ctx context.Context, args []string, stdin []byte, command string) (CommandResult, error) {
	count := int64(10)
	path := ""
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "-n":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError(command, "-n expects a non-negative integer")
			}
			parsed, err := strconv.ParseInt(args[index+1], 10, 64)
			if err != nil || parsed < 0 {
				return CommandResult{}, argumentError(command, "-n expects a non-negative integer")
			}
			count = parsed
			index++
		case argument == "--":
		case strings.HasPrefix(argument, "-"):
			return CommandResult{}, argumentError(command, "unknown option `"+argument+"`")
		default:
			path = argument
		}
	}
	if count == 0 {
		return CommandResult{}, argumentError(command, "-n 0 is degenerate; omit the command instead")
	}
	var data []byte
	switch {
	case len(stdin) > 0:
		data = stdin
	case path != "":
		validated, err := ValidateWorkspacePath(path)
		if err != nil {
			return CommandResult{}, err
		}
		data, err = b.effectiveRead(ctx, validated)
		if err != nil {
			return CommandResult{}, err
		}
	default:
		data = []byte{}
	}
	lines := splitLines(string(data))
	var selected []string
	if command == "head" {
		limit := count
		if int64(len(lines)) < limit {
			limit = int64(len(lines))
		}
		selected = lines[:limit]
	} else {
		start := int64(len(lines)) - count
		if start < 0 {
			start = 0
		}
		selected = lines[start:]
	}
	output := ""
	if len(selected) > 0 {
		output = strings.Join(selected, "\n") + "\n"
	}
	return CommandResult{Stdout: []byte(output)}, nil
}

func (b *Bash) wc(ctx context.Context, args []string, stdin []byte) (CommandResult, error) {
	flags, rest, err := parseFlags(args, map[byte]struct{}{'c': {}, 'l': {}, 'w': {}}, "wc")
	if err != nil {
		return CommandResult{}, err
	}
	if len(rest) > 1 {
		return CommandResult{}, argumentError("wc", "accepts at most one path")
	}
	var data []byte
	switch {
	case len(stdin) > 0:
		data = stdin
	case len(rest) == 1:
		path, validateErr := ValidateWorkspacePath(rest[0])
		if validateErr != nil {
			return CommandResult{}, validateErr
		}
		data, err = b.effectiveRead(ctx, path)
		if err != nil {
			return CommandResult{}, err
		}
	default:
		data = []byte{}
	}
	text := string(data)
	lineCount := 0
	if text != "" {
		lineCount = strings.Count(text, "\n")
		if !strings.HasSuffix(text, "\n") {
			lineCount++
		}
	}
	wordCount := len(strings.Fields(text))
	selected := []string{"l", "w", "c"}
	if len(flags) > 0 {
		selected = selected[:0]
		for _, flag := range []string{"c", "l", "w"} {
			if _, ok := flags[flag[0]]; ok {
				selected = append(selected, flag)
			}
		}
	}
	values := make([]string, 0, len(selected))
	for _, flag := range selected {
		switch flag {
		case "l":
			values = append(values, strconv.Itoa(lineCount))
		case "w":
			values = append(values, strconv.Itoa(wordCount))
		default:
			values = append(values, strconv.Itoa(len(data)))
		}
	}
	return CommandResult{Stdout: []byte(strings.Join(values, " ") + "\n")}, nil
}

func (b *Bash) url(ctx context.Context, args []string) (CommandResult, error) {
	ttl := int64(3600)
	path := ""
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "--ttl":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("url", "--ttl expects a positive integer")
			}
			parsed, err := strconv.ParseInt(args[index+1], 10, 64)
			if err != nil || parsed <= 0 {
				return CommandResult{}, argumentError("url", "--ttl expects a positive integer")
			}
			ttl = parsed
			index++
		case argument == "--":
		case strings.HasPrefix(argument, "-"):
			return CommandResult{}, argumentError("url", "unknown option `"+argument+"`")
		default:
			path = argument
		}
	}
	if path == "" {
		return CommandResult{}, argumentError("url", "a path is required")
	}
	validated, err := ValidateWorkspacePath(path)
	if err != nil {
		return CommandResult{}, err
	}
	url, err := b.backend.ReadURL(ctx, validated, ttl)
	if err != nil {
		return CommandResult{}, err
	}
	return CommandResult{Stdout: []byte(url + "\n")}, nil
}

func (b *Bash) grep(ctx context.Context, args []string, stdin []byte) (CommandResult, error) {
	flags, rest, err := parseFlags(args, map[byte]struct{}{'r': {}, 'n': {}, 'i': {}}, "grep")
	if err != nil {
		return CommandResult{}, err
	}
	if len(rest) == 0 || rest[0] == "" {
		return CommandResult{}, argumentError("grep", "a non-empty pattern is required")
	}
	pattern := rest[0]
	fold := false
	if _, ok := flags['i']; ok {
		fold = true
	}
	if len(rest) == 1 {
		matcher := pattern
		if fold {
			matcher = strings.ToLower(pattern)
		}
		hits := make([]string, 0)
		for index, line := range splitLines(string(stdin)) {
			haystack := line
			if fold {
				haystack = strings.ToLower(line)
			}
			if strings.Contains(haystack, matcher) {
				if _, numbered := flags['n']; numbered {
					hits = append(hits, fmt.Sprintf("%d:%s", index+1, line))
				} else {
					hits = append(hits, line)
				}
			}
		}
		if len(hits) == 0 {
			return CommandResult{Stdout: []byte{}, ExitCode: intPointer(1)}, nil
		}
		return CommandResult{Stdout: []byte(strings.Join(hits, "\n") + "\n")}, nil
	}
	path, err := ValidateWorkspacePath(rest[1])
	if err != nil {
		return CommandResult{}, err
	}
	hits, err := b.backend.Grep(ctx, pattern, path, GrepOptions{IgnoreCase: fold})
	if err != nil {
		return CommandResult{}, err
	}
	if len(hits) == 0 {
		return CommandResult{Stdout: []byte{}, ExitCode: intPointer(1)}, nil
	}
	stat, err := b.backend.Stat(ctx, path)
	if err != nil {
		return CommandResult{}, err
	}
	singleFile := stat.Node.Kind == NodeKindFile
	var builder strings.Builder
	for _, hit := range hits {
		number := ""
		if _, numbered := flags['n']; numbered {
			number = strconv.FormatInt(hit.LineNumber, 10) + ":"
		}
		if singleFile {
			builder.WriteString(number + hit.Line + "\n")
		} else {
			builder.WriteString(hit.Path + ":" + number + hit.Line + "\n")
		}
	}
	return CommandResult{Stdout: []byte(builder.String())}, nil
}

func (b *Bash) echo(ctx context.Context, stage shellStage) (CommandResult, error) {
	words := stage.argv[1:]
	if len(words) > 0 && words[0] == "--" {
		words = words[1:]
	}
	text := strings.Join(words, " ") + "\n"
	if stage.redirect == nil {
		return CommandResult{Stdout: []byte(text)}, nil
	}
	path, err := ValidateWorkspacePath(stage.redirect.path)
	if err != nil {
		return CommandResult{}, err
	}
	suffix := []byte(text)
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return CommandResult{}, err
		}
		var data []byte
		var base *string
		if shadowed, ok := b.shadow[path]; ok {
			if stage.redirect.append {
				data = append(append([]byte(nil), shadowed...), suffix...)
			} else {
				data = suffix
			}
		} else if stage.redirect.append {
			committed, readErr := b.committedReadMaybe(ctx, path)
			if readErr != nil {
				return CommandResult{}, readErr
			}
			if committed != nil {
				data = append(append([]byte(nil), committed...), suffix...)
				if b.backend.Capabilities().RevisionChain == RevisionChainFull {
					stat, statErr := b.backend.Stat(ctx, path)
					if statErr != nil {
						return CommandResult{}, statErr
					}
					base = stat.CurrentRevisionID
				}
			} else {
				data = suffix
			}
		} else {
			data = suffix
		}
		if _, err := b.backend.stagingWrite(ctx, session.ID(), path, data, WriteOptions{MimeType: "text/plain", BaseRevisionID: base}); err != nil {
			return CommandResult{}, err
		}
		b.shadow[path] = data
		return CommandResult{Stdout: []byte{}}, nil
	}
	data := suffix
	var base *string
	if stage.redirect.append {
		stat, statErr := b.backend.Stat(ctx, path)
		if statErr != nil {
			if fsErr, ok := AsError(statErr); !ok || fsErr.Code != "not_found" {
				return CommandResult{}, statErr
			}
		} else {
			existing, readErr := b.backend.Read(ctx, path)
			if readErr != nil {
				return CommandResult{}, readErr
			}
			data = append(append([]byte(nil), existing.Data...), suffix...)
			if b.backend.Capabilities().RevisionChain == RevisionChainFull {
				base = stat.CurrentRevisionID
			}
		}
	}
	if _, err := b.backend.Write(ctx, path, data, WriteOptions{MimeType: "text/plain", BaseRevisionID: base}); err != nil {
		return CommandResult{}, err
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) mkdir(ctx context.Context, args []string) (CommandResult, error) {
	flags, rest, err := parseFlags(args, map[byte]struct{}{'p': {}}, "mkdir")
	if err != nil {
		return CommandResult{}, err
	}
	paths := rest
	if len(paths) > 0 && paths[0] == "--" {
		paths = paths[1:]
	}
	if len(paths) == 0 {
		return CommandResult{}, argumentError("mkdir", "at least one path is required")
	}
	_, parents := flags['p']
	for _, raw := range paths {
		path, validateErr := ValidateWorkspacePath(raw)
		if validateErr != nil {
			return CommandResult{}, validateErr
		}
		if b.writeMode == WriteModeStaging {
			session, sessionErr := b.sessionOrError("staging")
			if sessionErr != nil {
				return CommandResult{}, sessionErr
			}
			if _, err := b.backend.stagingMkdir(ctx, session.ID(), path, parents); err != nil {
				return CommandResult{}, err
			}
		} else {
			if _, err := b.backend.Mkdir(ctx, path, parents, WriteOptions{}); err != nil {
				return CommandResult{}, err
			}
		}
		delete(b.shadow, path)
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) mv(ctx context.Context, args []string) (CommandResult, error) {
	rest := args
	if len(rest) > 0 && rest[0] == "--" {
		rest = rest[1:]
	}
	if len(rest) != 2 {
		return CommandResult{}, argumentError("mv", "expects a source and a destination")
	}
	source, err := ValidateWorkspacePath(rest[0])
	if err != nil {
		return CommandResult{}, err
	}
	destination, err := ValidateWorkspacePath(rest[1])
	if err != nil {
		return CommandResult{}, err
	}
	if err := b.move(ctx, source, destination); err != nil {
		return CommandResult{}, err
	}
	if b.writeMode == WriteModeStaging {
		if shadowed, ok := b.shadow[source]; ok {
			delete(b.shadow, source)
			b.shadow[destination] = shadowed
		}
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) cp(ctx context.Context, args []string) (CommandResult, error) {
	rest := args
	if len(rest) > 0 && rest[0] == "--" {
		rest = rest[1:]
	}
	if len(rest) != 2 {
		return CommandResult{}, argumentError("cp", "expects a source and a destination")
	}
	source, err := ValidateWorkspacePath(rest[0])
	if err != nil {
		return CommandResult{}, err
	}
	destination, err := ValidateWorkspacePath(rest[1])
	if err != nil {
		return CommandResult{}, err
	}
	data, err := b.effectiveRead(ctx, source)
	if err != nil {
		return CommandResult{}, err
	}
	if err := b.write(ctx, destination, data); err != nil {
		return CommandResult{}, err
	}
	if b.writeMode == WriteModeStaging {
		b.shadow[destination] = data
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) rm(ctx context.Context, args []string) (CommandResult, error) {
	flags, rest, err := parseFlags(args, map[byte]struct{}{'r': {}}, "rm")
	if err != nil {
		return CommandResult{}, err
	}
	paths := rest
	if len(paths) > 0 && paths[0] == "--" {
		paths = paths[1:]
	}
	if len(paths) == 0 {
		return CommandResult{}, argumentError("rm", "at least one path is required")
	}
	_, recursive := flags['r']
	for _, raw := range paths {
		path, validateErr := ValidateWorkspacePath(raw)
		if validateErr != nil {
			return CommandResult{}, validateErr
		}
		if err := b.remove(ctx, path, recursive); err != nil {
			return CommandResult{}, err
		}
		if b.writeMode == WriteModeStaging {
			delete(b.shadow, path)
		}
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) restore(ctx context.Context, args []string) (CommandResult, error) {
	paths := args
	if len(paths) > 0 && paths[0] == "--" {
		paths = paths[1:]
	}
	if len(paths) == 0 {
		return CommandResult{}, argumentError("restore", "at least one path is required")
	}
	for _, raw := range paths {
		path, err := ValidateWorkspacePath(raw)
		if err != nil {
			return CommandResult{}, err
		}
		if err := b.restorePath(ctx, path); err != nil {
			return CommandResult{}, err
		}
	}
	return CommandResult{Stdout: []byte{}}, nil
}

func (b *Bash) log(ctx context.Context, args []string) (CommandResult, error) {
	last := int64(100)
	path := ""
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "--last":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("log", "--last expects a positive integer")
			}
			parsed, err := strconv.ParseInt(args[index+1], 10, 64)
			if err != nil || parsed <= 0 {
				return CommandResult{}, argumentError("log", "--last expects a positive integer")
			}
			last = parsed
			index++
		case argument == "--":
		case strings.HasPrefix(argument, "-"):
			return CommandResult{}, argumentError("log", "unknown option `"+argument+"`")
		default:
			path = argument
		}
	}
	validated := ""
	if path != "" {
		normalized, err := ValidateWorkspacePath(path)
		if err != nil {
			return CommandResult{}, err
		}
		validated = normalized
	}
	entries, err := b.backend.Log(ctx, validated, last)
	if err != nil {
		return CommandResult{}, err
	}
	encoded, err := json.Marshal(entries)
	if err != nil {
		return CommandResult{}, internalError("failed to encode log entries")
	}
	return CommandResult{Stdout: append(encoded, '\n')}, nil
}

func (b *Bash) undo(ctx context.Context, args []string) (CommandResult, error) {
	if b.writeMode == WriteModeStaging {
		return CommandResult{}, newError(
			"unsupported",
			"undo cannot be staged",
			stringPointer("commit or abort the staging session and run undo in direct mode"),
			nil,
			stringPointer("write_mode_staging"),
			false,
		)
	}
	toSavepoint := ""
	onConflict := "skip"
	positional := make([]string, 0)
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch argument {
		case "--to":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("undo", "--to expects a savepoint JSON token")
			}
			toSavepoint = args[index+1]
			index++
		case "--on-conflict":
			if index+1 >= len(args) {
				return CommandResult{}, argumentError("undo", "--on-conflict expects skip or abort")
			}
			value := args[index+1]
			if value != "skip" && value != "abort" {
				return CommandResult{}, argumentError("undo", "--on-conflict expects skip or abort")
			}
			onConflict = value
			index++
		case "--":
		default:
			positional = append(positional, argument)
		}
	}
	if toSavepoint != "" {
		savepoint, err := parseSavepoint(toSavepoint)
		if err != nil {
			return CommandResult{}, err
		}
		report, err := b.backend.UndoTo(ctx, *savepoint, UndoToOptions{OnConflict: ConflictPolicy(onConflict)})
		if err != nil {
			return CommandResult{}, err
		}
		encoded, err := json.Marshal(report)
		if err != nil {
			return CommandResult{}, internalError("failed to encode the undo report")
		}
		return CommandResult{Stdout: append(encoded, '\n')}, nil
	}
	if len(positional) != 2 {
		return CommandResult{}, argumentError("undo", "use `undo -- <path> <revision-id>` or `undo --to <json>`")
	}
	path, err := ValidateWorkspacePath(positional[0])
	if err != nil {
		return CommandResult{}, err
	}
	result, err := b.backend.Undo(ctx, path, positional[1], WriteOptions{})
	if err != nil {
		return CommandResult{}, err
	}
	encoded, err := json.Marshal(result)
	if err != nil {
		return CommandResult{}, internalError("failed to encode the undo result")
	}
	return CommandResult{Stdout: append(encoded, '\n')}, nil
}

func (b *Bash) edit(ctx context.Context, args []string) (CommandResult, error) {
	rest := args
	if len(rest) > 0 && rest[0] == "--" {
		rest = rest[1:]
	}
	if len(rest) != 3 {
		return CommandResult{}, argumentError("edit", "expects <path> <old> <new>")
	}
	path, err := ValidateWorkspacePath(rest[0])
	if err != nil {
		return CommandResult{}, err
	}
	oldText, newText := rest[1], rest[2]
	var result any
	if b.writeMode == WriteModeStaging {
		session, err := b.sessionOrError("staging")
		if err != nil {
			return CommandResult{}, err
		}
		if shadowed, ok := b.shadow[path]; ok {
			text := string(shadowed)
			matches := countOccurrences(text, oldText)
			if matches == 0 {
				return CommandResult{}, newError(
					"not_found",
					"pattern not found in "+path,
					stringPointer("re-read the staged content"),
					&path,
					stringPointer("edit_pattern"),
					false,
				)
			}
			if matches > 1 {
				return CommandResult{}, newError(
					"conflict",
					fmt.Sprintf("pattern is not unique in %s (%d matches)", path, matches),
					stringPointer("include more surrounding context to disambiguate"),
					&path,
					stringPointer("edit_pattern"),
					false,
				)
			}
			updated := []byte(strings.Replace(text, oldText, newText, 1))
			record, err := b.backend.stagingWrite(ctx, session.ID(), path, updated, WriteOptions{})
			if err != nil {
				return CommandResult{}, err
			}
			b.shadow[path] = updated
			result = record
		} else {
			record, err := b.backend.stagingEdit(ctx, session.ID(), path, oldText, newText, WriteOptions{})
			if err != nil {
				return CommandResult{}, err
			}
			result = record
			current, readErr := b.readMaybe(ctx, path)
			if readErr != nil {
				return CommandResult{}, readErr
			}
			if current != nil {
				b.shadow[path] = []byte(strings.Replace(string(current), oldText, newText, 1))
			}
		}
	} else {
		node, err := b.backend.Edit(ctx, path, oldText, newText, WriteOptions{})
		if err != nil {
			return CommandResult{}, err
		}
		result = node
	}
	encoded, err := json.Marshal(result)
	if err != nil {
		return CommandResult{}, internalError("failed to encode the edit result")
	}
	return CommandResult{Stdout: append(encoded, '\n')}, nil
}

func (b *Bash) diff(ctx context.Context, args []string) (CommandResult, error) {
	var revA, revB string
	rest := make([]string, 0)
	for index := 0; index < len(args); index++ {
		argument := args[index]
		switch {
		case argument == "--rev":
			if index+2 >= len(args) {
				return CommandResult{}, argumentError("diff", "--rev expects two revision ids")
			}
			revA, revB = args[index+1], args[index+2]
			index += 2
		case argument == "--":
		case strings.HasPrefix(argument, "-"):
			return CommandResult{}, argumentError("diff", "unknown option `"+argument+"`")
		default:
			rest = append(rest, argument)
		}
	}
	if revA != "" && revB != "" {
		if len(rest) != 1 {
			return CommandResult{}, argumentError("diff", "--rev form expects exactly one path")
		}
		path, err := ValidateWorkspacePath(rest[0])
		if err != nil {
			return CommandResult{}, err
		}
		left, err := b.backend.ReadRevisionContent(ctx, revA)
		if err != nil {
			return CommandResult{}, err
		}
		right, err := b.backend.ReadRevisionContent(ctx, revB)
		if err != nil {
			return CommandResult{}, err
		}
		output := unifiedDiff(
			path+"@"+revA,
			splitLines(string(left)),
			path+"@"+revB,
			splitLines(string(right)),
		)
		return CommandResult{Stdout: []byte(output)}, nil
	}
	if len(rest) == 0 {
		return CommandResult{}, argumentError("diff", "a path is required")
	}
	leftPath, err := ValidateWorkspacePath(rest[0])
	if err != nil {
		return CommandResult{}, err
	}
	rightPath := leftPath
	if len(rest) > 1 {
		rightPath, err = ValidateWorkspacePath(rest[1])
		if err != nil {
			return CommandResult{}, err
		}
	}
	var left, right []byte
	if len(rest) > 1 {
		left, err = b.readMaybe(ctx, leftPath)
		if err != nil {
			return CommandResult{}, err
		}
		right, err = b.readMaybe(ctx, rightPath)
		if err != nil {
			return CommandResult{}, err
		}
	} else {
		left, err = b.committedReadMaybe(ctx, leftPath)
		if err != nil {
			return CommandResult{}, err
		}
		right = left
		if shadowed, ok := b.shadow[leftPath]; ok {
			right = shadowed
		}
	}
	if left == nil {
		left = []byte{}
	}
	if right == nil {
		right = []byte{}
	}
	output := unifiedDiff(leftPath, splitLines(string(left)), rightPath, splitLines(string(right)))
	return CommandResult{Stdout: []byte(output)}, nil
}

func (b *Bash) savepoint(ctx context.Context) (CommandResult, error) {
	savepoint, err := b.backend.Savepoint(ctx)
	if err != nil {
		return CommandResult{}, err
	}
	encoded, err := json.Marshal(savepoint)
	if err != nil {
		return CommandResult{}, internalError("failed to encode the savepoint")
	}
	return CommandResult{Stdout: append(encoded, '\n')}, nil
}

func parseSavepoint(value string) (*Savepoint, error) {
	var parsed struct {
		Workspace string `json:"workspace"`
		Watermark string `json:"watermark"`
		CreatedAt string `json:"created_at"`
	}
	if err := json.Unmarshal([]byte(value), &parsed); err != nil {
		return nil, argumentError("undo", "--to expects a savepoint JSON token")
	}
	if parsed.Workspace == "" || parsed.Watermark == "" || parsed.CreatedAt == "" {
		return nil, argumentError("undo", "--to expects {workspace, watermark, created_at}")
	}
	return &Savepoint{Workspace: parsed.Workspace, Watermark: parsed.Watermark, CreatedAt: parsed.CreatedAt}, nil
}

var _ bashBackend = (*Client)(nil)
