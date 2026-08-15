# Spike: `brush-parser` AST 需显式拒绝的节点类型数量与代码量级

Status: Done · Owner: holtfs 团队 · Date: 2026-08-15 · Outcome: **GO**

## Question

[ADR-0004](../../docs/adr/0004-shell-layer-reuse-strategy.md)（Proposed）提议 L2 shell 复用 `brush-parser` 只做解析、自研受限执行器，对不支持的 AST 节点**显式拒绝**并产出结构化错误。待验证：需要拒绝的节点类型数量与拒绝代码量级——确认「复用解析 + 自写拒绝」确实比全自研（~1k 行词法）省事，而非把复杂度从词法搬到 AST 遍历。

若无解：ADR-0004 回退为完全自研（anchor spec §8 原方案）。

## Method

独立 crate `/tmp/holtfs-spikes/brush-parser-ast/`，rustc 1.95.0 / edition 2021 / **brush-parser 0.4.0**（crates.io，MIT）。

31 条语料覆盖：10 条 agent 真实命令（应全支持）+ 21 条必须拒绝的输入（命令替换、反引号、参数展开、tilde、赋值、后台执行、time、!、fd 复制、进程替换、for/if/while/subshell/brace-group/function/extended-test、heredoc、算术、brace expansion）。每条经 `Parser::parse_program` 解析后用一个 walker 遍历 AST，把每个节点分类为「支持」或「拒绝（记类型与证据）」。

## Findings

1. ✅ **31 条语料 0 解析失败**——brush-parser 对全部输入（包括畸形与攻击样本）都给出了 AST 或干净的解析错误，无 panic、无挂起。

2. ✅ **拒绝面是封闭且小的：21 种拒绝类型，walker 仅 147 行**。实测输出：

   ```text
   === corpus: 31 commands, 0 parse failures ===
   --- rejection kinds (21 distinct) ---
     cmd:assignment / cmd:extended-test / cmd:function-def / cmd:process-subst
     compound:{brace-group,for,if,subshell,while}（本语料 5 种；全集 10 种）
     pipeline:bang / pipeline:timed
     redirect:{heredoc,herestring 归并,kind:&>/<>,target:fd-dup/proc-subst}
     separator:async
     word:{arithmetic,backquote-subst,brace,command-subst,param-expansion,tilde}
   ```

3. ✅ **支持的子集全部正确通过**：`ls -la`、`grep -r "x" /src | head -20`、`echo > / >>`、`&&`、`find -name '*.md'`、`rm -rf` 等 10 条全部只命中支持特征（`redirect:>`/`>>`、Simple command、Word），无误伤。

4. ✅ **命令级 AST 枚举变体共 50 个，其中约 13 个支持、37 个拒绝**（逐个清点 `brush_parser::ast` / `word.rs` 0.4.0）：

   | 枚举 | 变体数 | 支持 | 拒绝 |
   |---|---|---|---|
   | `Command` | 4 | Simple | Compound, Function, ExtendedTest |
   | `CompoundCommand` | 10 | — | 全部 10 个 |
   | `CommandPrefixOrSuffixItem` | 4 | IoRedirect, Word | AssignmentWord, ProcessSubstitution |
   | `IoRedirect` | 4 | File | HereDocument, HereString, OutputAndError |
   | `IoFileRedirectKind` | 7 | Read, Write, Append | ReadAndWrite, Clobber, DuplicateInput, DuplicateOutput |
   | `IoFileRedirectTarget` | 4 | Filename | Fd, ProcessSubstitution, Duplicate |
   | `SeparatorOperator` | 2 | Sequence | Async |
   | `PipelineTimed` | 2 | — | 2 |
   | `AndOr` | 2 | And, Or | — |
   | `WordPiece` | 11 | Text, SingleQuotedText, DoubleQuotedSequence, EscapeSequence | AnsiCQuoted, Gettext, Tilde, ParameterExpansion, CommandSubstitution, BackquotedCommandSubstitution, ArithmeticExpression |
   | **合计** | **50** | **~13** | **~37** |

   （brace expansion 不走 `WordPiece`，是独立的 `word::parse_brace_expansions` 二次解析，需单独调一次——本 spike 的一个实测坑：它对普通词也返回 `Some([Text(...)])`，必须递归查 `Expr` 变体才算真 brace。）

5. ✅ **拒绝逻辑是浅模式匹配，不含递归下降之外的复杂度**。walker 结构：`walk_program → walk_pipeline → walk_command → walk_items → walk_redirect / walk_word`，六个函数共 147 行（整个 spike 含语料驱动 256 行）。每个拒绝点一行 `v.reject(kind, evidence)` 即对应产线的一个结构化 `FsError { code: "unsupported_syntax", hint: … }`。

6. ⚠️ **AST 是公开 API 但会演进**：brush-parser 0.4.0 正在为 winnow 重写做脚手架（当前生产路径仍是 PEG parser），`ParserOptions.parser_impl` 已暴露实现选择。缓解：锁次版本号、拒绝逻辑集中在单模块、契约测试钉死行为。

## Decision

**GO。** ADR-0004 的 Rust 侧前提成立：「复用 brush-parser 解析 + 自写拒绝」显著优于全自研——拒绝面是 37 个枚举变体的浅模式匹配（~150 行），而自研词法要正确处理引号嵌套、转义、here-doc 边界等全部边界情况（anchor spec §8 估 ~1k 行且风险更高）。落地规则：

1. **拒绝映射为结构化错误**：每个拒绝类型对应 `FsError { code: "unsupported_syntax", hint }`，hint 面向 agent 可读（如 `process substitution <(...) not supported; run the inner command first and pipe from its output`）。hint 文案是 L2 的核心资产（ADR-0004 已述）。
2. **brace expansion 需单独调 `word::parse_brace_expansions` 检测**，不能只看 `WordPiece`（实测坑，见 Finding 4）。
3. **锁定 brush-parser 次版本**（`brush-parser = "=0.4.0"` 或 `~0.4`），升级需重跑本 spike 语料作为契约测试。
4. **两个 spike 其一已 GO**：ADR-0004 转 Accepted 还差 `spike-just-bash-ifilesystem-conformance.md`（Node 侧）。

## Risks identified

1. ⚠️ **AST 演进风险**：上游 winnow 重写可能改 AST 形状。CI 钉死：本 spike 的 31 条语料应固化为 `holtfs-shell` 的契约测试，升级 brush-parser 版本时必跑。
2. ⚠️ **拒绝列表的完备性依赖语料覆盖**：本语料覆盖 21 种拒绝，但 `IoFileRedirectTarget::Duplicate`、`PipelineTimed` 等长尾变体是清点枚举补全的（walker 是穷尽 match，新变体会在编译期暴露——Rust 穷尽性检查天然防漏）。上线前 walker 必须是**无通配符的穷尽 match**，保证新增变体编译失败而非静默放行。

## 复现

```bash
cd /tmp/holtfs-spikes/brush-parser-ast && cargo run
# 期望：31 commands, 0 parse failures；21 distinct rejection kinds；支持语料零误伤
```
