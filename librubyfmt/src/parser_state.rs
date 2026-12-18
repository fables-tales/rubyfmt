use crate::comment_block::{CommentBlock, Merge};
use crate::delimiters::BreakableDelims;
use crate::file_comments::FileComments;
use crate::heredoc_string::{HeredocKind, HeredocSegment, HeredocString};
use crate::line_tokens::*;
use crate::render_queue_writer::RenderQueueWriter;
use crate::render_targets::{
    BaseQueue, Breakable, BreakableCallChainEntry, BreakableEntry, ConditionalKeyword,
    ConditionalLayoutEntry,
};
use crate::types::{ColNumber, LineNumber, SourceOffset};
use log::debug;
use std::borrow::Cow;
use std::io::{self, Write};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FormattingContext {
    Main,
    Binary,
    ClassOrModule,
    Def,
    IfOp,
    Pattern,
    StringEmbexpr,
    HashType(HashType),
    ListElement(ListElementPolicy),
    Splat,
    BlockArgument,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ListElementPolicy {
    /// The element must be a primary expression, so a command-style call is never valid
    PrimaryOnly,
    /// The element is the sole argument of a call-like construct, where a command-style call is valid
    AllowSoleCommandCall,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HashType {
    SymbolKey,
    HashRocket,
}

#[derive(Debug, Clone, Copy)]
struct IndentDepth {
    depth: ColNumber,
}

impl IndentDepth {
    fn new() -> Self {
        IndentDepth { depth: 0 }
    }

    fn increment(&mut self) {
        self.depth += 1;
    }

    fn decrement(&mut self) {
        self.depth -= 1;
    }

    fn get(self) -> u32 {
        self.depth
    }
}

#[derive(Debug)]
pub struct ParserState<'src> {
    indent_depth: IndentDepth,
    start_of_line: Vec<bool>,
    suppress_comments_stack: Vec<bool>,
    render_queue: BaseQueue<'src>,
    current_orig_line_number: LineNumber,
    comments_hash: FileComments<'src>,
    heredoc_strings: Vec<HeredocString<'src>>,
    comments_to_insert: Option<CommentBlock>,
    breakable_entry_stack: Vec<Breakable<'src>>,
    formatting_context: Vec<FormattingContext>,
    insert_user_newlines: bool,
    spaces_after_last_newline: ColNumber,
    scopes: Vec<Vec<&'src [u8]>>,
    /// Whether we're currently rendering inside a squiggly heredoc's content.
    /// Used to mark nested non-squiggly heredocs so they don't get incorrect indentation.
    inside_squiggly_heredoc: bool,
    /// When true, strip blank lines that would otherwise be prepended to an extracted comment
    /// block. Used during call-chain element offset jumps, where a trailing-dot blank line in
    /// the source must not produce an invalid blank line before a leading-dot comment.
    suppress_blank_before_comment: bool,
    popped_heredoc_final_newline: bool,
}

struct RenderedHeredocBody<'src> {
    segments: Vec<HeredocSegment>,
    pending_heredocs: Vec<HeredocString<'src>>,
    stripped_final_newline: bool,
}

impl<'src> ParserState<'src> {
    pub(crate) fn scope_has_variable(&self, s: &[u8]) -> bool {
        self.scopes.last().expect("it's never empty").contains(&s)
    }
    pub(crate) fn new_scope<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.scopes.push(vec![]);
        f(self);
        self.scopes.pop();
    }
    pub(crate) fn bind_variable(&mut self, s: &'src [u8]) {
        self.scopes.last_mut().expect("it's never empty").push(s);
    }
    pub(crate) fn push_heredoc_content<F>(
        &mut self,
        symbol: impl Into<Cow<'src, [u8]>>,
        kind: HeredocKind,
        end_line: LineNumber,
        formatting_func: F,
    ) where
        F: FnOnce(&mut ParserState<'src>),
    {
        let body = self.render_heredoc_body(kind, formatting_func);

        // Update line number and clear out any comments we might have rendered in e.g. an embexpr
        //
        // (Ignore this comment extraction, we've already rendered them elsewhere)
        let _ = self.comments_hash.extract_comments_to_line(
            self.current_orig_line_number,
            end_line,
            false,
        );
        self.current_orig_line_number = end_line;

        self.heredoc_strings.extend(body.pending_heredocs);
        self.heredoc_strings.push(HeredocString::new(
            symbol.into(),
            kind,
            body.segments,
            self.current_spaces(),
            body.stripped_final_newline,
        ));
    }

    /// Formats a heredoc body in a fresh, zero-indentation render state.
    fn render_heredoc_body<F>(
        &mut self,
        kind: HeredocKind,
        formatting_func: F,
    ) -> RenderedHeredocBody<'src>
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        let current_line = self.current_orig_line_number;

        let mut outer = std::mem::replace(self, ParserState::new(FileComments::default()));
        self.comments_hash = std::mem::take(&mut outer.comments_hash);
        self.start_of_line = std::mem::take(&mut outer.start_of_line);
        self.current_orig_line_number = current_line;
        self.inside_squiggly_heredoc = kind.is_squiggly() || outer.inside_squiggly_heredoc;

        formatting_func(self);

        let body = RenderedHeredocBody {
            segments: self.render_to_segments(),
            pending_heredocs: std::mem::take(&mut self.heredoc_strings),
            stripped_final_newline: self.popped_heredoc_final_newline,
        };

        // Give the inherited state back to the outer parser state. Any
        // heredoc-local formatting state is discarded with `self`.
        outer.comments_hash = std::mem::take(&mut self.comments_hash);
        outer.start_of_line = std::mem::take(&mut self.start_of_line);
        *self = outer;

        body
    }

    pub(crate) fn emit_heredoc_start(&mut self, symbol: &'src [u8], kind: HeredocKind) {
        self.push_concrete_token(ConcreteLineToken::HeredocStart { kind, symbol });
    }

    pub(crate) fn emit_heredoc_close(&mut self, symbol: Vec<u8>) {
        self.push_concrete_token(ConcreteLineToken::HeredocClose { symbol });
    }

    pub(crate) fn magic_handle_comments_for_multiline_arrays<F>(
        &mut self,
        end_line: Option<LineNumber>,
        f: F,
    ) where
        F: FnOnce(&mut ParserState<'src>),
    {
        let current_line_number = self.current_orig_line_number;
        self.new_block(|ps| {
            ps.shift_comments();
        });
        f(self);
        // Reset here -- this resets when we emit newlines, but this may be out of date
        // if the most recent array didn't emit a newline
        self.reset_space_count();
        let new_line_number = self.current_orig_line_number;
        if new_line_number > current_line_number {
            // Only wind forward if the next line is empty or a comment
            if self.comments_hash.is_empty_line(new_line_number + 1) {
                if let Some(end_line) = end_line {
                    self.wind_dumping_comments_until_line(end_line);
                }
                if self
                    .comments_to_insert
                    .as_ref()
                    .is_some_and(|comments| comments.has_comments())
                {
                    self.push_concrete_token(ConcreteLineToken::HardNewLine);
                }
                let index = if let Some(be) = self.breakable_entry_stack.last() {
                    be.len()
                } else {
                    self.index_of_prev_hard_newline().unwrap_or(0)
                };
                self.shift_comments_at_index(index);
            } else {
                self.shift_comments();
            }
        }
    }

    pub(crate) fn has_comment_in_offset_span(
        &self,
        start_offset: SourceOffset,
        end_offset: SourceOffset,
    ) -> bool {
        self.comments_hash
            .has_comment_in_offsets(start_offset, end_offset)
    }

    pub(crate) fn reset_space_count(&mut self) {
        self.spaces_after_last_newline = self.current_spaces();
    }

    pub(crate) fn dedent<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.end_indent();
        f(self);
        self.start_indent();
    }

    pub(crate) fn start_indent(&mut self) {
        self.indent_depth.increment();
    }

    pub(crate) fn start_indent_for_call_chain(&mut self) {
        self.push_concrete_token(ConcreteLineToken::BeginCallChainIndent)
    }

    pub(crate) fn end_indent_for_call_chain(&mut self) {
        self.push_concrete_token(ConcreteLineToken::EndCallChainIndent)
    }

    pub(crate) fn end_indent(&mut self) {
        self.indent_depth.decrement();
    }

    pub(crate) fn with_start_of_line<F>(&mut self, start_of_line: bool, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.start_of_line.push(start_of_line);
        f(self);
        self.start_of_line.pop();
    }

    pub(crate) fn breakable_of<F>(&mut self, delims: BreakableDelims, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.shift_comments();
        let mut be = BreakableEntry::new(delims, &self.formatting_context);
        be.push_line_number(self.current_orig_line_number);
        self.breakable_entry_stack
            .push(Breakable::DelimiterExpr(be));

        self.new_block(|ps| {
            ps.emit_collapsing_newline();
            f(ps);
            ps.emit_collapsing_newline();
        });

        // The last newline is in the old block, so we need
        // to reset to ensure that any comments between now and the
        // next newline are at the right indentation level
        self.reset_space_count();
        // Make sure we shift comments before ending the breakable.
        // This ensures that comments inside breakables never end up rendering
        // outside their delimiters.
        self.shift_comments();
        self.emit_soft_indent();

        let insert_be = self
            .breakable_entry_stack
            .pop()
            .expect("cannot have empty here because we just pushed")
            .into_breakable_entry()
            .expect("This should be the BreakableEntry we just pushed");
        self.push_target(ConcreteLineTokenAndTargets::BreakableEntry(insert_be));
    }

    /// A version of `breakable_of` for list-like things that use whitespace delimiters.
    /// At the moment, this is only for conditions in a `when` clause
    pub(crate) fn inline_breakable_of<F>(&mut self, delims: BreakableDelims, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.shift_comments();
        let mut be = BreakableEntry::new(delims, &self.formatting_context);
        be.push_line_number(self.current_orig_line_number);
        self.breakable_entry_stack
            .push(Breakable::DelimiterExpr(be));

        self.new_block(|ps| f(ps));

        // The last newline is in the old block, so we need
        // to reset to ensure that any comments between now and the
        // next newline are at the right indentation level
        self.reset_space_count();
        self.shift_comments();

        let insert_be = self
            .breakable_entry_stack
            .pop()
            .expect("cannot have empty here because we just pushed")
            .into_breakable_entry()
            .expect("This should be the BreakableEntry we just pushed");
        self.push_target(ConcreteLineTokenAndTargets::BreakableEntry(insert_be));
    }

    pub(crate) fn breakable_call_chain_of<F>(&mut self, is_user_multilined: bool, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.shift_comments();
        let be = BreakableCallChainEntry::new(&self.formatting_context, is_user_multilined);
        self.breakable_entry_stack.push(Breakable::CallChain(be));

        f(self);

        let insert_bcce = self
            .breakable_entry_stack
            .pop()
            .expect("cannot have empty here because we just pushed")
            .into_breakable_call_chain()
            .expect("This should be the BreakableCallChainEntry we just pushed");
        self.push_target(ConcreteLineTokenAndTargets::BreakableCallChainEntry(
            insert_bcce,
        ));
    }

    pub(crate) fn new_block<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.start_indent();
        f(self);
        self.end_indent();
    }

    pub(crate) fn with_formatting_context<F>(&mut self, fc: FormattingContext, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        self.formatting_context.push(fc);
        f(self);
        self.formatting_context.pop();
    }

    pub(crate) fn with_statement_context<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        if self.current_formatting_context_forbids_command_calls() {
            self.with_formatting_context(FormattingContext::Main, f);
        } else {
            f(self);
        }
    }

    pub(crate) fn on_line(&mut self, line_number: LineNumber) {
        if line_number < self.current_orig_line_number {
            return;
        }
        debug!("on_line called: {}", line_number);

        for be in self.breakable_entry_stack.iter_mut().rev() {
            be.push_line_number(line_number);
        }

        if let Some((comments, last_comment_line)) = self.comments_hash.extract_comments_to_line(
            self.current_orig_line_number,
            line_number,
            self.suppress_blank_before_comment,
        ) {
            self.push_comments(comments);
            self.current_orig_line_number =
                std::cmp::max(self.current_orig_line_number, last_comment_line);
        }

        debug!("lns: {} {}", line_number, self.current_orig_line_number);
        if line_difference_requires_newline(line_number, self.current_orig_line_number)
            && self.insert_user_newlines
        {
            self.insert_extra_newline_at_last_newline();
        }

        self.current_orig_line_number = line_number;
    }

    pub(crate) fn at_offset(&mut self, source_offset: SourceOffset) {
        self.on_line(self.get_line_number_for_offset(source_offset));
    }

    pub(crate) fn emit_indent(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Indent {
            depth: self.current_spaces(),
        });
    }

    pub(crate) fn at_start_of_line(&self) -> bool {
        *self
            .start_of_line
            .last()
            .expect("start of line is never_empty")
    }

    pub(crate) fn has_comments_in_line(
        &self,
        start_line: LineNumber,
        end_line: LineNumber,
    ) -> bool {
        self.comments_hash
            .has_comments_in_lines(start_line, end_line)
    }

    pub(crate) fn insert_comment_collection(&mut self, comments: CommentBlock) {
        self.comments_to_insert.merge(
            comments
                .enforce_at_least_one_space_after_comment_symbol()
                .apply_spaces(self.spaces_after_last_newline),
        );
    }

    pub(crate) fn emit_op(&mut self, op: &'src [u8]) {
        self.push_concrete_token(ConcreteLineToken::Op { op });
    }

    pub(crate) fn emit_double_quote(&mut self) {
        self.push_concrete_token(ConcreteLineToken::DoubleQuote);
    }

    pub(crate) fn emit_string_content(&mut self, s: impl Into<Cow<'src, [u8]>>) {
        let content = self.advance_line_number_for_content(s);
        self.push_concrete_token(ConcreteLineToken::LTStringContent { content });
    }

    /// Emit a quoted-string interior as raw heredoc content.
    ///
    /// `preserve_whitespace` keeps the bytes out of squiggly indent and
    /// trailing-whitespace trimming: a newline here is string content, not a
    /// heredoc line boundary.
    pub(crate) fn emit_quoted_string_content(&mut self, s: impl Into<Cow<'src, [u8]>>) {
        let content = self.advance_line_number_for_content(s).into_owned();
        self.push_concrete_token(ConcreteLineToken::RawHeredocContent {
            content,
            preserve_whitespace: true,
        });
    }

    fn advance_line_number_for_content(
        &mut self,
        s: impl Into<Cow<'src, [u8]>>,
    ) -> Cow<'src, [u8]> {
        let content = s.into();
        let newline_count = content.iter().filter(|&&b| b == b'\n').count() as LineNumber;
        self.current_orig_line_number += newline_count;
        for be in self.breakable_entry_stack.iter_mut().rev() {
            be.push_line_number(self.current_orig_line_number);
        }
        content
    }

    pub(crate) fn emit_ident(&mut self, ident: &'src [u8]) {
        self.push_concrete_token(ConcreteLineToken::DirectPart { part: ident.into() });
    }

    pub(crate) fn emit_method_name(&mut self, name: &'src [u8]) {
        self.push_concrete_token(ConcreteLineToken::MethodName { name });
    }

    pub(crate) fn emit_newline(&mut self) {
        self.shift_comments();
        self.push_concrete_token(ConcreteLineToken::HardNewLine);
        self.render_heredocs(false);
        self.spaces_after_last_newline = self.current_spaces();
    }

    /// Emit a hard newline token without triggering heredoc rendering.
    /// Used when we need to manually control when heredocs are rendered.
    pub(crate) fn emit_hard_newline_in_heredoc(&mut self) {
        self.push_concrete_token(ConcreteLineToken::HardNewLine);
    }

    pub(crate) fn wind_dumping_comments_until_line(&mut self, line_number: LineNumber) {
        self.wind_dumping_comments(Some(line_number))
    }

    pub(crate) fn wind_dumping_comments_until_offset(&mut self, source_offset: SourceOffset) {
        self.wind_dumping_comments_until_line(self.get_line_number_for_offset(source_offset))
    }

    /// Advances `current_orig_line_number` to (at least) the line containing
    /// `source_offset`, without winding/extracting comments and without
    /// pushing the new line number into any active breakable entries.
    pub(crate) fn advance_line_number_for_offset_without_marking_multiline(
        &mut self,
        source_offset: SourceOffset,
    ) {
        let line_number = self.get_line_number_for_offset(source_offset);
        self.current_orig_line_number = line_number.max(self.current_orig_line_number);
    }

    pub(crate) fn wind_dumping_comments(&mut self, maybe_max_line_number: Option<LineNumber>) {
        // Return early if we're already at/past
        // the max line number
        if maybe_max_line_number.is_some_and(|ln| ln <= self.current_orig_line_number) {
            return;
        }

        self.on_line(self.current_orig_line_number + 1);
        let should_iter = |ps: &ParserState, ln| {
            // If we have a max line number, it will be the last token
            // of an expression (e.g. the `end` of a `do`/`end` block), so it's
            // fine if we wind forward to that line
            if maybe_max_line_number.is_some_and(|max| ln + 1 == max) {
                return true;
            }

            ps.comments_hash.still_in_file(ln + 1)
                && (ps.comments_hash.has_line(ln + 1) || ps.comments_hash.is_empty_line(ln + 1))
                && maybe_max_line_number.is_none_or(|max_line| ln + 1 < max_line)
        };
        while should_iter(self, self.current_orig_line_number) {
            // If the next line is empty (no comment, no Ruby code), and we have
            // actual comment content accumulated, add a blank line to preserve
            // the visual gap between comment groups.
            if !self
                .comments_hash
                .has_line(self.current_orig_line_number + 1)
                && self
                    .comments_hash
                    .is_empty_line(self.current_orig_line_number + 1)
                && let Some(comments) = self.comments_to_insert.as_mut()
                && comments.line_count() > 0
            {
                comments.add_line(b"".into());
            }
            self.on_line(self.current_orig_line_number + 1);
        }
    }

    pub(crate) fn emit_end(&mut self) {
        if !self.last_token_is_a_newline() {
            self.emit_newline();
        }
        if self.at_start_of_line() {
            self.emit_indent();
        }
        self.push_concrete_token(ConcreteLineToken::End);
    }

    pub(crate) fn emit_comma(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Comma);
    }

    pub(crate) fn shift_comments(&mut self) {
        let idx_of_prev_hard_newline = self.index_of_prev_hard_newline();
        self.shift_comments_at_index(idx_of_prev_hard_newline.unwrap_or(0));
    }

    pub(crate) fn shift_comments_at_index(&mut self, index: usize) {
        if let Some(new_comments) = self.comments_to_insert.take() {
            self.insert_concrete_tokens(index, new_comments.into_line_tokens());
        }
    }

    pub(crate) fn emit_soft_newline(&mut self) {
        self.new_block(|ps| ps.shift_comments());
        let hd = self.gather_heredocs();
        self.push_abstract_token(AbstractLineToken::SoftNewline(hd));
        self.spaces_after_last_newline = self.current_spaces();
    }

    pub(crate) fn emit_soft_indent(&mut self) {
        self.push_abstract_token(AbstractLineToken::SoftIndent {
            depth: self.current_spaces(),
        });
    }

    pub(crate) fn emit_collapsing_newline(&mut self) {
        if !self.last_token_is_a_newline() {
            let hd = self.gather_heredocs();
            self.push_abstract_token(AbstractLineToken::CollapsingNewLine(hd));
        }
        self.spaces_after_last_newline = self.current_spaces();
    }

    pub(crate) fn emit_after_call_chain(&mut self) {
        self.push_concrete_token(ConcreteLineToken::AfterCallChain)
    }

    pub(crate) fn emit_space(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Space);
    }

    pub(crate) fn emit_open_paren(&mut self) {
        self.push_concrete_token(ConcreteLineToken::OpenParen);
    }

    pub(crate) fn emit_comma_space(&mut self) {
        self.push_concrete_token(ConcreteLineToken::CommaSpace)
    }

    pub(crate) fn emit_close_paren(&mut self) {
        self.push_concrete_token(ConcreteLineToken::CloseParen);
    }

    pub(crate) fn emit_slash(&mut self) {
        self.push_concrete_token(ConcreteLineToken::SingleSlash);
    }

    pub(crate) fn emit_close_curly_bracket(&mut self) {
        self.push_concrete_token(ConcreteLineToken::CloseCurlyBracket);
    }

    pub(crate) fn emit_open_curly_bracket(&mut self) {
        self.push_concrete_token(ConcreteLineToken::OpenCurlyBracket);
    }

    pub(crate) fn emit_close_square_bracket(&mut self) {
        self.push_concrete_token(ConcreteLineToken::CloseSquareBracket);
    }

    pub(crate) fn emit_open_square_bracket(&mut self) {
        self.push_concrete_token(ConcreteLineToken::OpenSquareBracket);
    }

    pub(crate) fn emit_rescue(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Keyword { keyword: b"rescue" });
    }

    pub(crate) fn emit_case_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Keyword { keyword: b"case" });
    }

    pub(crate) fn emit_when_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Keyword { keyword: b"when" });
    }

    pub(crate) fn emit_in_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Keyword { keyword: b"in" });
    }

    pub(crate) fn emit_do_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::DoKeyword);
    }

    pub(crate) fn emit_class_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::ClassKeyword);
    }

    pub(crate) fn emit_module_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::ModuleKeyword);
    }

    pub(crate) fn emit_else(&mut self) {
        self.emit_conditional_keyword(b"else");
    }

    pub(crate) fn emit_data(&mut self, data: &'src [u8]) {
        self.push_concrete_token(ConcreteLineToken::DirectPart {
            part: Cow::Borrowed(data),
        })
    }

    pub(crate) fn current_formatting_context_requires_parens(&self) -> bool {
        self.current_formatting_context() == FormattingContext::Binary
            || self.current_formatting_context() == FormattingContext::IfOp
    }

    pub(crate) fn current_formatting_context_forbids_command_calls(&self) -> bool {
        matches!(
            self.current_formatting_context(),
            FormattingContext::ListElement(ListElementPolicy::PrimaryOnly)
                | FormattingContext::HashType(_)
                | FormattingContext::Splat
                | FormattingContext::BlockArgument
        )
    }

    pub(crate) fn hash_type_from_formatting_context(&self) -> Option<&HashType> {
        self.formatting_context
            .iter()
            .filter_map(|fc| match fc {
                FormattingContext::HashType(hash_type) => Some(hash_type),
                _ => None,
            })
            .next_back()
    }

    pub(crate) fn emit_dot(&mut self) {
        self.push_concrete_token(ConcreteLineToken::Dot);
    }

    pub(crate) fn emit_lonely_operator(&mut self) {
        self.push_concrete_token(ConcreteLineToken::LonelyOperator);
    }

    pub(crate) fn emit_colon_colon(&mut self) {
        self.push_concrete_token(ConcreteLineToken::ColonColon);
    }

    pub(crate) fn current_formatting_context(&self) -> FormattingContext {
        *self
            .formatting_context
            .last()
            .expect("formatting context is never empty")
    }

    pub(crate) fn get_line_number_for_offset(&self, source_offset: SourceOffset) -> LineNumber {
        self.comments_hash.get_line_number_for_offset(source_offset)
    }

    pub(crate) fn render_heredocs(&mut self, skip: bool) {
        // Drain to process heredocs in declaration order (FIFO).
        // When multiple heredocs are declared on the same line (e.g., #{<<A} middle #{<<B}),
        // they are pushed in order [A, B], so we iterate in that order to render A before B.
        let heredocs = std::mem::take(&mut self.heredoc_strings);
        for next_heredoc in heredocs {
            let want_newline = !self.last_token_is_a_newline();
            if want_newline {
                self.push_concrete_token(ConcreteLineToken::HardNewLine);
            }

            let kind = next_heredoc.kind;
            let symbol = next_heredoc.closing_symbol();
            let space_count = next_heredoc.indent;
            let stripped_final_newline = next_heredoc.stripped_final_newline;
            let string_contents = next_heredoc.render_as_bytes();

            // When inside a squiggly heredoc context and this is a non-squiggly heredoc,
            // emit RawHeredocContent tokens so the content won't receive squiggly indentation.
            let emit_as_raw = self.inside_squiggly_heredoc && !kind.is_squiggly();

            if !string_contents.is_empty() {
                if emit_as_raw {
                    self.push_concrete_token(ConcreteLineToken::RawHeredocContent {
                        content: string_contents,
                        preserve_whitespace: false,
                    });
                } else {
                    self.push_concrete_token(ConcreteLineToken::DirectPart {
                        part: Cow::Owned(string_contents),
                    });
                }
                self.emit_newline();
            } else if stripped_final_newline {
                // The body is a single blank line (e.g. `<<~RUBY\n\nRUBY`).
                // Rendering strips the only newline, so re-emit it here to
                // preserve the blank line.
                self.emit_newline();
            }

            if emit_as_raw {
                // For bare/dash heredocs inside squiggly context, emit the close as raw content
                let close_content = if kind.is_bare() {
                    symbol
                } else {
                    // Dash heredocs can have indented close
                    let indent = crate::util::get_indent(space_count as usize);
                    let mut content = indent.into_owned();
                    content.extend_from_slice(&symbol);
                    content
                };
                self.push_concrete_token(ConcreteLineToken::RawHeredocContent {
                    content: close_content,
                    preserve_whitespace: false,
                });
            } else {
                if !kind.is_bare() {
                    self.push_concrete_token(ConcreteLineToken::Indent { depth: space_count });
                }
                self.emit_heredoc_close(symbol);
            }

            if !skip {
                self.emit_newline();
            }
        }
    }

    pub(crate) fn emit_def_keyword(&mut self) {
        self.push_concrete_token(ConcreteLineToken::DefKeyword);
    }

    pub(crate) fn emit_keyword(&mut self, keyword: &'static [u8]) {
        self.push_concrete_token(ConcreteLineToken::Keyword { keyword });
    }

    pub(crate) fn emit_conditional_keyword(&mut self, contents: &'static [u8]) {
        self.push_concrete_token(ConcreteLineToken::ConditionalKeyword { contents });
    }
}

impl<'src> ParserState<'src> {
    pub(crate) fn new(fc: FileComments<'src>) -> Self {
        ParserState {
            indent_depth: IndentDepth::new(),
            start_of_line: vec![true],
            suppress_comments_stack: vec![false],
            render_queue: BaseQueue::default(),
            current_orig_line_number: 0,
            comments_hash: fc,
            heredoc_strings: vec![],
            comments_to_insert: None,
            breakable_entry_stack: vec![],
            formatting_context: vec![FormattingContext::Main],
            insert_user_newlines: true,
            spaces_after_last_newline: 0,
            scopes: vec![vec![]],
            inside_squiggly_heredoc: false,
            suppress_blank_before_comment: false,
            popped_heredoc_final_newline: false,
        }
    }

    pub(crate) fn consume_to_render_queue(self) -> Vec<ConcreteLineTokenAndTargets<'src>> {
        self.render_queue.into_tokens()
    }

    pub(crate) fn gather_heredocs(&mut self) -> Option<Vec<HeredocString<'src>>> {
        if self.heredoc_strings.is_empty() {
            None
        } else {
            Some(std::mem::take(&mut self.heredoc_strings))
        }
    }

    pub(crate) fn push_comments(&mut self, comments: CommentBlock) {
        if !self
            .suppress_comments_stack
            .last()
            .expect("comments stack is never empty")
        {
            let line_count = comments.line_count();
            let trailing_comment = comments.is_trailing();
            self.insert_comment_collection(comments);
            if !trailing_comment {
                self.current_orig_line_number += line_count as LineNumber;
            }
        }
    }

    pub(crate) fn insert_extra_newline_at_last_newline(&mut self) {
        let idx = self.index_of_prev_hard_newline();
        let insert_idx = idx.unwrap_or(0);

        if let Some(entry) = self.breakable_entry_stack.last_mut() {
            entry.insert_at(
                insert_idx,
                std::iter::once(AbstractLineToken::ConcreteLineToken(
                    ConcreteLineToken::HardNewLine,
                )),
            );
        } else {
            self.insert_concrete_tokens(
                insert_idx,
                std::iter::once(ConcreteLineToken::HardNewLine),
            );
        }
    }

    pub(crate) fn current_spaces(&self) -> ColNumber {
        2 * self.indent_depth.get()
    }

    pub(crate) fn disable_user_newlines(&mut self) {
        self.insert_user_newlines = false;
    }

    pub(crate) fn mark_heredoc_final_newline_popped(&mut self) {
        self.popped_heredoc_final_newline = true;
    }

    pub(crate) fn with_user_newlines_disabled<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        let saved_newlines = self.insert_user_newlines;
        let saved_blank = self.suppress_blank_before_comment;
        self.insert_user_newlines = false;
        self.suppress_blank_before_comment = true;

        f(self);

        self.insert_user_newlines = saved_newlines;
        self.suppress_blank_before_comment = saved_blank;
    }

    pub(crate) fn last_token_is_a_newline(&self) -> bool {
        match self.breakable_entry_stack.last() {
            Some(be) => be.last_token_is_a_newline(),
            None => self.render_queue.last_token_is_a_newline(),
        }
    }

    pub(crate) fn index_of_prev_hard_newline(&self) -> Option<usize> {
        match self.breakable_entry_stack.last() {
            Some(be) => be.index_of_prev_newline(),
            None => self.render_queue.index_of_prev_newline(),
        }
    }

    /// Convert the render queue to heredoc segments. This separates content into
    /// Normal segments (which should receive squiggly indentation) and Raw segments
    /// (content from nested non-squiggly heredocs that should not be indented).
    pub(crate) fn render_to_segments(&mut self) -> Vec<HeredocSegment> {
        // First, render to get the final token stream (resolving breakable entries)
        let rqw = RenderQueueWriter::new(std::mem::take(&mut self.render_queue).into_tokens());
        let final_tokens = rqw.into_tokens();

        let mut segments = Vec::new();
        let mut current_normal = Vec::new();

        fn flush_normal(current: &mut Vec<u8>, segments: &mut Vec<HeredocSegment>) {
            if !current.is_empty() {
                segments.push(HeredocSegment::Normal(std::mem::take(current)));
            }
        }

        for token in final_tokens {
            match token {
                ConcreteLineToken::RawHeredocContent {
                    content,
                    preserve_whitespace,
                } => {
                    flush_normal(&mut current_normal, &mut segments);
                    segments.push(HeredocSegment::Raw {
                        content,
                        preserve_whitespace,
                    });
                }
                token => {
                    // Accumulate into normal content
                    current_normal.extend_from_slice(&token.into_ruby());
                }
            }
        }

        // Flush any remaining normal content
        flush_normal(&mut current_normal, &mut segments);
        segments
    }

    pub(crate) fn has_pending_heredocs(&self) -> bool {
        !self.heredoc_strings.is_empty()
    }

    pub(crate) fn with_preserved_pending_heredocs<F>(&mut self, f: F)
    where
        F: FnOnce(&mut ParserState<'src>),
    {
        let saved = std::mem::take(&mut self.heredoc_strings);
        f(self);
        let from_f = std::mem::take(&mut self.heredoc_strings);
        self.heredoc_strings = saved;
        self.heredoc_strings.extend(from_f);
    }

    pub(crate) fn write<W: Write>(self, writer: &mut W) -> io::Result<()> {
        let rqw = RenderQueueWriter::new(self.consume_to_render_queue());
        rqw.write(writer)
    }

    pub(crate) fn dangerously_convert(
        t: AbstractLineToken<'src>,
    ) -> ConcreteLineTokenAndTargets<'src> {
        match t {
            AbstractLineToken::ConcreteLineToken(clt) => {
                ConcreteLineTokenAndTargets::ConcreteLineToken(clt)
            }
            AbstractLineToken::BreakableEntry(be) => {
                ConcreteLineTokenAndTargets::BreakableEntry(be)
            }
            AbstractLineToken::BreakableCallChainEntry(bcce) => {
                ConcreteLineTokenAndTargets::BreakableCallChainEntry(bcce)
            }
            _ => panic!("failed to convert"),
        }
    }

    pub(crate) fn flush_start_of_file_comments(&mut self) {
        match self
            .comments_hash
            .take_start_of_file_contiguous_comment_lines()
        {
            None => {
                // Seed `current_orig_line_number` to one less than the line of the first real content
                // in the file so that the very first `on_line` call won't produce leading blank lines
                let first_content_line = self.comments_hash.first_content_line().unwrap_or(1);
                self.current_orig_line_number = first_content_line.saturating_sub(1);
            }
            Some(comments) => {
                let comments = comments.enforce_at_least_one_space_after_comment_symbol();
                let line_count = comments.line_count();
                for token in comments.into_line_tokens() {
                    self.push_concrete_token(token);
                }
                self.current_orig_line_number = line_count as LineNumber;
            }
        }
    }

    pub(crate) fn insert_concrete_tokens(
        &mut self,
        insert_idx: usize,
        clts: impl IntoIterator<Item = ConcreteLineToken<'src>>,
    ) {
        match self.breakable_entry_stack.last_mut() {
            Some(be) => be.insert_at(
                insert_idx,
                clts.into_iter().map(AbstractLineToken::ConcreteLineToken),
            ),
            None => self.render_queue.insert_at(
                insert_idx,
                clts.into_iter()
                    .map(ConcreteLineTokenAndTargets::ConcreteLineToken),
            ),
        }
    }

    pub(crate) fn push_concrete_token(&mut self, t: ConcreteLineToken<'src>) {
        match self.breakable_entry_stack.last_mut() {
            Some(be) => be.push(AbstractLineToken::ConcreteLineToken(t)),
            None => self
                .render_queue
                .push(ConcreteLineTokenAndTargets::ConcreteLineToken(t)),
        }
    }

    pub(crate) fn push_target(&mut self, t: ConcreteLineTokenAndTargets<'src>) {
        match self.breakable_entry_stack.last_mut() {
            Some(be) => be.push(t.into()),
            None => self.render_queue.push(t),
        }
    }

    pub(crate) fn push_abstract_token(&mut self, t: AbstractLineToken<'src>) {
        match self.breakable_entry_stack.last_mut() {
            Some(be) => be.push(t),
            None => self.render_queue.push(Self::dangerously_convert(t)),
        }
    }

    /// Format a conditional modifier expression (e.g., `x if y` or `x unless y`).
    pub(crate) fn conditional_layout_of<FP, FS>(
        &mut self,
        keyword: ConditionalKeyword,
        format_predicate: FP,
        format_statement: FS,
    ) where
        FP: FnOnce(&mut ParserState<'src>),
        FS: FnOnce(&mut ParserState<'src>),
    {
        // Save and clear any pending comments to prevent them from being
        // inserted into the conditional layout
        let saved_comments = self.comments_to_insert.take();

        let entry = ConditionalLayoutEntry::new(keyword, self.current_spaces());
        self.breakable_entry_stack
            .push(Breakable::InlineConditional(entry));

        // Format in source order — statement before predicate — so that
        // `on_line` calls advance in the order of the source
        self.with_start_of_line(false, |ps| {
            ps.new_block(format_statement);
        });

        let statement_heredocs = std::mem::take(&mut self.heredoc_strings);
        let entry = self
            .breakable_entry_stack
            .last_mut()
            .expect("just pushed InlineConditional")
            .as_conditional_layout_mut()
            .expect("just pushed InlineConditional");
        entry.gather_heredocs(statement_heredocs);
        entry.switch_to_predicate();

        self.with_start_of_line(false, |ps| {
            ps.new_block(format_predicate);
        });

        let predicate_heredocs = std::mem::take(&mut self.heredoc_strings);
        self.breakable_entry_stack
            .last_mut()
            .expect("just pushed InlineConditional")
            .as_conditional_layout_mut()
            .expect("just pushed InlineConditional")
            .gather_heredocs(predicate_heredocs);

        let cle = self
            .breakable_entry_stack
            .pop()
            .expect("just pushed InlineConditional")
            .into_conditional_layout()
            .expect("InlineConditional always returns Some from into_conditional_layout");

        // Preserve any comments that were extracted during the conditional
        // (e.g. a trailing `# comment` on the modifier line) so they aren't
        // dropped when restoring the comments that were pending beforehand.
        // The accumulated comments may have an inner-scope indent baked in
        // (from `apply_spaces` at capture time), so re-apply at the
        // conditional's outer indent before merging.
        let outer_spaces = self.current_spaces();
        let accumulated = self
            .comments_to_insert
            .take()
            .map(|c| c.apply_spaces(outer_spaces));
        self.comments_to_insert = saved_comments;
        if let Some(acc) = accumulated {
            self.comments_to_insert.merge(acc);
        }

        self.push_target(ConcreteLineTokenAndTargets::ConditionalLayoutEntry(cle));
    }
}

pub fn line_difference_requires_newline(to_line: LineNumber, from_line: LineNumber) -> bool {
    (to_line > from_line) && (to_line - from_line >= 2)
}
