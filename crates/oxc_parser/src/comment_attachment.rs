//! Assign source comments to AST nodes.
//!
//! Each comment is owned by the deepest node containing it, or by a child of that node next to it.
//! A child is next to the comment if only whitespace and comments are between them, or for the
//! preceding child, also a comma on the comment's line.
//!
//! * If both children are next to it, the comment trails the preceding child if it is on the same
//!   line as the end of that child or the comma after it, and a line break follows it before the
//!   following child. Otherwise it leads the following child.
//! * If only one is, the comment leads or trails that child.
//! * If neither is, the comment is dangling on the containing node.
//!
//! Annotation comments (`@__PURE__` and `#__NO_SIDE_EFFECTS__`) instead lead the call or function
//! they apply to. They are assigned while parsing, when they are applied, and unassigned if that
//! node is discarded, as when the parser rewinds.
//!
//! The other comments are assigned by walking Program after parsing. The walk only descends into
//! children containing unassigned comments.
//!
//! A comment whose owner is [`NodeId::ROOT`] is unassigned until parsing finishes. Program is the
//! only node with that ID and is not complete until then.

use std::ops::Range;

use oxc_allocator::ArenaVec;
use oxc_ast::{
    AstKind, Comment, CommentContent, CommentPlacement,
    ast::{
        BindingPattern, BindingProperty, ClassElement, Declaration, Decorator,
        ExportDefaultDeclarationKind, Expression, FormalParameter, JSXChild, ObjectPropertyKind,
        Program, Statement, TSSignature, TSTemplateLiteralType, TSThisParameter, TSType,
        TemplateLiteral,
    },
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{identifier::is_white_space, line_terminator::is_line_terminator, node::NodeId};

use crate::{ParserConfig as Config, ParserImpl};

/// Reusable buffers for walks, to avoid allocating for each walk.
#[derive(Default)]
pub struct CommentAttacher {
    pending: Vec<u32>,
    frames: Vec<Frame>,
}

/// A node containing pending comments, which are assigned in it unless a child contains them.
#[derive(Clone, Copy)]
struct Frame {
    node_id: NodeId,
    /// Depth of the node in the walk.
    depth: u32,
    /// Index in `pending` of the first comment after the children visited so far.
    cursor: u32,
    /// End of the range of `pending` inside the node.
    end: u32,
    /// Last child visited.
    preceding: Option<NodeId>,
    /// End of the last child visited. Children starting before it are out of source order.
    preceding_end: u32,
}

/// Comment state before parsing nodes which are discarded without rewinding.
#[derive(Clone, Copy)]
pub struct CommentCheckpoint {
    prev_token_end: u32,
    token_start: u32,
    assigned_comments: u32,
}

impl<'a, C: Config> ParserImpl<'a, C> {
    /// Assign an unassigned comment.
    fn assign_comment(&mut self, index: usize, node_id: NodeId, placement: CommentPlacement) {
        let comment = &mut self.lexer.trivia_builder.comments[index];
        debug_assert_eq!(comment.node_id.get(), NodeId::ROOT);
        comment.node_id.set(node_id);
        comment.placement = placement;
        self.assigned_comments += 1;
    }

    /// Assign the unassigned comments in `range` by walking the node `visit` visits, which
    /// contains them.
    #[expect(clippy::cast_possible_truncation, reason = "Comment counts fit within u32 offsets")]
    fn walk_comments(&mut self, range: Range<usize>, visit: impl FnOnce(&mut Walker<'_, 'a>)) {
        let trivia = &mut self.lexer.trivia_builder;
        let pending = &mut self.comment_attacher.pending;
        pending.clear();
        pending.extend(
            range
                .filter(|&index| trivia.comments[index].node_id.get() == NodeId::ROOT)
                .map(|index| index as u32),
        );
        if pending.is_empty() {
            return;
        }
        self.assigned_comments += pending.len() as u32;
        let mut walker = Walker::new(
            &mut trivia.comments,
            &trivia.comma_comments,
            &mut self.comment_attacher,
            self.source_text,
        );
        visit(&mut walker);
        walker.finish();
    }

    /// Unassign comments in source which is parsed again, or whose nodes are discarded.
    ///
    /// ```text
    /// await /x/u; f(/* @__PURE__ */ g()); import 'z';
    /// |__________________________________|
    ///  parsed again as a module, after `import` is found
    ///
    /// /* @__PURE__ */: owner g() from the first parse -> ROOT (pending) -> assigned again
    /// ```
    #[cold]
    #[inline(never)]
    pub(crate) fn unassign_comments(&mut self, span: Span) {
        let comments = &mut self.lexer.trivia_builder.comments;
        let start = partition_before(comments, comments.len(), span.start);
        for comment in &mut comments[start..] {
            if comment.span.start >= span.end {
                break;
            }
            if comment.node_id.get() != NodeId::ROOT {
                comment.node_id.set(NodeId::ROOT);
                self.assigned_comments -= 1;
            }
        }
    }

    /// Unassign comments assigned after a checkpoint, whose owners may be discarded.
    /// `prev_token_end` and `token_start` are the end of the previous token and the start of the
    /// current token at the checkpoint.
    ///
    /// Nodes completed after the checkpoint start at or after `token_start`, so they own comments
    /// after `prev_token_end` as leading or dangling comments. Comments between the tokens which
    /// trail a node were assigned before the checkpoint.
    ///
    /// ```text
    /// previous token end     checkpoint token start
    ///                   | gap |-------------------- reparsed region
    /// trailing in gap   -> keep its earlier owner
    /// leading in gap    -> release owner
    /// assigned in reparsed region -> release owner
    /// ```
    #[cold]
    #[inline(never)]
    pub(crate) fn rewind_comments(&mut self, prev_token_end: u32, token_start: u32) {
        let comments = &mut self.lexer.trivia_builder.comments;
        let start = partition_before(comments, comments.len(), prev_token_end);
        for comment in &mut comments[start..] {
            if comment.node_id.get() != NodeId::ROOT
                && (comment.span.start >= token_start
                    || comment.placement != CommentPlacement::Trailing)
            {
                comment.node_id.set(NodeId::ROOT);
                self.assigned_comments -= 1;
            }
        }
    }

    pub(crate) fn comment_checkpoint(&self) -> CommentCheckpoint {
        CommentCheckpoint {
            prev_token_end: self.prev_token_end,
            token_start: self.cur_token().start(),
            assigned_comments: self.assigned_comments,
        }
    }

    /// Unassign comments owned by nodes parsed after `checkpoint`, which are discarded, as when
    /// rewinding to it.
    ///
    /// ```text
    /// interface I extends a, /* @__PURE__ */ f() {}
    ///                       ^                ^^^
    ///                       checkpoint       invalid heritage, discarded
    /// /* @__PURE__ */ -> ROOT (pending) -> eligible for the enclosing walk
    /// ```
    pub(crate) fn discard_comments(&mut self, checkpoint: CommentCheckpoint) {
        if self.assigned_comments != checkpoint.assigned_comments {
            self.rewind_comments(checkpoint.prev_token_end, checkpoint.token_start);
        }
    }

    /// Restore the comment state before the current token, after resuming parsing at it with the
    /// comments before it last, maybe at other indices. Only parsing from the token assigns them.
    pub(crate) fn resume_comments(&mut self) {
        self.unassign_comments(Span::new(self.prev_token_end, u32::MAX));
    }

    /// Assign comments to the node an annotation applies to.
    ///
    /// ```text
    /// f(a, /* @__PURE__ */
    ///      g())
    ///      ^^^
    ///      call receiving the annotation
    /// /* @__PURE__ */ -> Leading on g()
    /// ```
    pub(crate) fn attach_annotation_comments(&mut self, start: u32, end: u32, node_id: NodeId) {
        for index in start as usize..end as usize {
            let comment = &self.lexer.trivia_builder.comments[index];
            if matches!(comment.content, CommentContent::Pure | CommentContent::NoSideEffects)
                && comment.node_id.get() == NodeId::ROOT
            {
                self.assign_comment(index, node_id, CommentPlacement::Leading);
            }
        }
    }

    /// Unassign comments in initializers of `CoverInitializedName`s which were not converted to
    /// assignment targets. These are syntax errors, and the initializers are discarded with the
    /// commas in them.
    #[cold]
    #[inline(never)]
    #[expect(clippy::cast_possible_truncation, reason = "Comment counts fit within u32 offsets")]
    fn unassign_cover_initialized_name_comments(&mut self) {
        for expr in std::mem::take(&mut self.state.cover_initialized_name).into_values() {
            self.unassign_comments(expr.span);
            let trivia = &mut self.lexer.trivia_builder;
            let len = trivia.comments.len();
            let start = partition_before(&trivia.comments, len, expr.span.start) as u32;
            let end = partition_before(&trivia.comments, len, expr.span.end) as u32;
            trivia.comma_comments.retain(|index| !(start..end).contains(index));
        }
    }

    /// Assign the remaining comments by walking Program.
    ///
    /// ```text
    /// source: /* only */       assigned = 0, lexed = 1
    ///               |
    ///               v
    ///           walk Program -> Dangling on Program
    /// ```
    pub(crate) fn attach_remaining_comments(&mut self, program: &Program<'a>) {
        if !self.state.cover_initialized_name.is_empty() {
            self.unassign_cover_initialized_name_comments();
        }
        let len = self.lexer.trivia_builder.comments.len();
        if self.assigned_comments as usize != len {
            self.walk_comments(0..len, |walker| walker.visit_program(program));
        }
    }
}

/// Assign every comment to Program after the parsed AST has been discarded.
///
/// ```text
/// foo(/* x */               fatal parse error
///     |                     parsed tree discarded
///     +-------------------> Dangling on the replacement Program
/// ```
pub fn attach_comments_to_program(comments: &mut [Comment]) {
    for comment in comments {
        comment.node_id.set(NodeId::ROOT);
        comment.placement = CommentPlacement::Dangling;
    }
}

pub struct Walker<'w, 'a> {
    pending_this_param: Option<&'a TSThisParameter<'a>>,
    comments: &'w mut [Comment],
    /// Sorted indices of comments following a comma on the same line.
    comma_comments: &'w [u32],
    pending: &'w [u32],
    frames: &'w mut Vec<Frame>,
    source_text: &'w str,
    /// Depth of the current node. Only children of the innermost frame's node can own comments.
    depth: u32,
}

impl<'w> Walker<'w, '_> {
    #[expect(clippy::cast_possible_truncation, reason = "Comment counts fit within u32 offsets")]
    fn new(
        comments: &'w mut [Comment],
        comma_comments: &'w [u32],
        attacher: &'w mut CommentAttacher,
        source_text: &'w str,
    ) -> Self {
        let CommentAttacher { pending, frames } = attacher;
        frames.clear();
        // The root node of the walk is the only child of this frame, and contains every comment.
        frames.push(Frame {
            node_id: NodeId::ROOT,
            depth: 0,
            cursor: 0,
            end: pending.len() as u32,
            preceding: None,
            preceding_end: 0,
        });
        Self {
            comments,
            comma_comments,
            pending,
            frames,
            source_text,
            depth: 0,
            pending_this_param: None,
        }
    }

    fn finish(mut self) {
        while let Some(frame) = self.frames.pop() {
            self.assign_rest(frame);
        }
    }

    /// Visit a child of the innermost frame's node. Returns whether it contains pending comments.
    fn child(&mut self, node_id: NodeId, span: Span) -> bool {
        let frame = self.frames.last_mut().unwrap();
        if span.start < frame.preceding_end {
            return false;
        }
        let mut frame = *frame;
        while frame.cursor < frame.end {
            let index = self.pending[frame.cursor as usize];
            if self.comments[index as usize].span.end > span.start {
                break;
            }
            self.assign(index, &frame, Some((node_id, span.start)));
            frame.cursor += 1;
        }
        let start = frame.cursor;
        let mut end = start;
        if end < frame.end {
            if self.comment_start(frame.end - 1) < span.end {
                end = frame.end;
            } else {
                while self.comment_start(end) < span.end {
                    end += 1;
                }
            }
        }
        frame.cursor = end;
        frame.preceding = Some(node_id);
        frame.preceding_end = span.end;
        *self.frames.last_mut().unwrap() = frame;
        if start == end {
            return false;
        }
        self.frames.push(Frame {
            node_id,
            depth: frame.depth + 1,
            cursor: start,
            end,
            preceding: None,
            preceding_end: span.start,
        });
        true
    }

    /// Visit a decorator preceding the span of `statement`, the next child of the innermost
    /// frame's node, e.g. `@dec export class C {}`. Comments before the decorator are assigned
    /// as if the statement started at the decorator. Returns whether the decorator contains
    /// pending comments.
    fn decorator_before_statement(&mut self, decorator: &Decorator<'_>, statement: NodeId) -> bool {
        let mut frame = *self.frames.last().unwrap();
        while frame.cursor < frame.end {
            let index = self.pending[frame.cursor as usize];
            if self.comments[index as usize].span.end > decorator.span.start {
                break;
            }
            self.assign(index, &frame, Some((statement, decorator.span.start)));
            frame.cursor += 1;
        }
        let start = frame.cursor;
        while frame.cursor < frame.end && self.comment_start(frame.cursor) < decorator.span.end {
            frame.cursor += 1;
        }
        let end = frame.cursor;
        *self.frames.last_mut().unwrap() = frame;
        if start == end {
            return false;
        }
        self.frames.push(Frame {
            node_id: decorator.node_id(),
            depth: frame.depth + 1,
            cursor: start,
            end,
            preceding: None,
            preceding_end: decorator.span.start,
        });
        true
    }

    fn comment_start(&self, position: u32) -> u32 {
        self.comments[self.pending[position as usize] as usize].span.start
    }

    /// Visit a node behind an enum, without walking it unless it contains pending comments.
    #[inline]
    fn enter_enum(&mut self, node_id: NodeId, span: Span) -> bool {
        let frame = self.frames.last().unwrap();
        if self.depth == frame.depth {
            self.child(node_id, span)
        } else {
            // A frame was pushed for this node by an enclosing enum, or it is in a child without
            // pending comments.
            frame.depth == self.depth + 1 && frame.node_id == node_id
        }
    }

    /// Assign comments after the last child of a frame's node.
    fn assign_rest(&mut self, frame: Frame) {
        for position in frame.cursor..frame.end {
            let index = self.pending[position as usize];
            self.assign(index, &frame, None);
        }
    }

    /// Assign a comment in a frame's node, after its children visited so far.
    ///
    /// `following` is the next child and its start.
    fn assign(&mut self, index: u32, frame: &Frame, following: Option<(NodeId, u32)>) {
        let preceding = frame.preceding.filter(|_| {
            self.comma_comments.binary_search(&index).is_ok()
                || self.follows(index, frame.preceding_end)
        });
        let following = following.filter(|&(_, start)| self.precedes(index, start));
        let (node_id, placement) = match (preceding, following) {
            (Some(preceding), Some((following, following_start))) => {
                if trails_preceding(
                    self.comments,
                    index as usize,
                    frame.preceding_end,
                    following_start,
                ) {
                    (preceding, CommentPlacement::Trailing)
                } else {
                    (following, CommentPlacement::Leading)
                }
            }
            (Some(preceding), None) => (preceding, CommentPlacement::Trailing),
            (None, Some((following, _))) => (following, CommentPlacement::Leading),
            (None, None) => (frame.node_id, CommentPlacement::Dangling),
        };
        let comment = &mut self.comments[index as usize];
        comment.node_id.set(node_id);
        comment.placement = placement;
    }

    /// Whether only whitespace and comments separate the comment from a preceding child ending at
    /// `preceding_end`.
    fn follows(&self, index: u32, preceding_end: u32) -> bool {
        let mut index = index as usize;
        loop {
            let start = self.comments[index].span.start;
            if start < preceding_end {
                return false;
            }
            // Line comments may end with whitespace, so the gap starts after the previous comment.
            let gap_start = index.checked_sub(1).map_or(preceding_end, |previous| {
                self.comments[previous].span.end.max(preceding_end)
            });
            if !self.source_text[gap_start as usize..start as usize].chars().all(is_whitespace) {
                return false;
            }
            if gap_start == preceding_end {
                return true;
            }
            index -= 1;
        }
    }

    /// Whether only whitespace and comments separate the comment from a following child starting
    /// at `following_start`.
    #[expect(clippy::cast_possible_truncation, reason = "Source offsets fit within u32")]
    fn precedes(&self, index: u32, following_start: u32) -> bool {
        let mut index = index as usize;
        let mut position = self.comments[index].span.end;
        loop {
            if position > following_start {
                return false;
            }
            let gap = &self.source_text[position as usize..following_start as usize];
            position = following_start - gap.trim_start_matches(is_whitespace).len() as u32;
            if position == following_start {
                return true;
            }
            index += 1;
            if index == self.comments.len() || self.comments[index].span.start != position {
                return false;
            }
            position = self.comments[index].span.end;
        }
    }
}

/// Whether a comment between two nodes trails the first, rather than leading the second.
///
/// It does if it is on the same line as the first node, and that line ends after it or after
/// later comments before the second node. In `a, /* x */ // y` both comments trail `a`, and in
/// `a, /* x */ b` the comment leads `b`.
///
/// `from` is the end of the first node and `to` is the start of the second.
fn trails_preceding(comments: &[Comment], index: usize, from: u32, to: u32) -> bool {
    let mut first = index;
    loop {
        if comments[first].preceded_by_newline() {
            return false;
        }
        if first == 0 || comments[first - 1].span.start < from {
            break;
        }
        first -= 1;
    }
    let mut last = index;
    while !comments[last].followed_by_newline() {
        last += 1;
        if last == comments.len() || comments[last].span.start >= to {
            return false;
        }
    }
    true
}

/// Index of the first of `comments[..end]` which starts at or after `pos`. It is usually `end` or
/// close to it, but many comments may be after `pos` after a rewind.
fn partition_before(comments: &[Comment], end: usize, pos: u32) -> usize {
    let limit = end.saturating_sub(4);
    let mut index = end;
    while index > limit {
        if comments[index - 1].span.start < pos {
            return index;
        }
        index -= 1;
    }
    comments[..index].partition_point(|comment| comment.span.start < pos)
}

/// Decorators preceding a statement's span, e.g. `@dec export class C {}`.
fn decorators_before<'s, 'a>(statement: &'s Statement<'a>) -> &'s [Decorator<'a>] {
    let class = match statement {
        Statement::ExportDeclaration(decl) => match &decl.declaration {
            Declaration::ClassDeclaration(class) => class,
            _ => return &[],
        },
        Statement::ExportDefaultDeclaration(decl) => match &decl.declaration {
            ExportDefaultDeclarationKind::ClassDeclaration(class) => class,
            _ => return &[],
        },
        _ => return &[],
    };
    let start = statement.span().start;
    let len = class.decorators.partition_point(|decorator| decorator.span.start < start);
    &class.decorators[..len]
}

fn is_whitespace(c: char) -> bool {
    is_white_space(c) || is_line_terminator(c)
}

macro_rules! prune {
    ($($visit:ident, $walk:ident, $ty:ident;)*) => {
        $(
            fn $visit(&mut self, it: &$ty<'a>) {
                if self.enter_enum(it.node_id(), it.span()) {
                    walk::$walk(self, it);
                }
            }
        )*
    };
}

impl<'a> Visit<'a> for Walker<'_, 'a> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        self.depth += 1;
        if self.depth == self.frames.last().unwrap().depth + 1 {
            self.child(kind.node_id(), kind.span());
        }
    }

    fn leave_node(&mut self, _kind: AstKind<'a>) {
        if self.frames.last().unwrap().depth == self.depth {
            let frame = self.frames.pop().unwrap();
            self.assign_rest(frame);
        }
        self.depth -= 1;
    }

    // Quasis and expressions are visited in source order, interleaved.
    fn visit_template_literal(&mut self, it: &TemplateLiteral<'a>) {
        let kind = AstKind::TemplateLiteral(self.alloc(it));
        self.enter_node(kind);
        for (index, quasi) in it.quasis.iter().enumerate() {
            self.visit_template_element(quasi);
            if let Some(expression) = it.expressions.get(index) {
                self.visit_expression(expression);
            }
        }
        self.leave_node(kind);
    }

    fn visit_ts_template_literal_type(&mut self, it: &TSTemplateLiteralType<'a>) {
        let kind = AstKind::TSTemplateLiteralType(self.alloc(it));
        self.enter_node(kind);
        for (index, quasi) in it.quasis.iter().enumerate() {
            self.visit_template_element(quasi);
            if let Some(ts_type) = it.types.get(index) {
                self.visit_ts_type(ts_type);
            }
        }
        self.leave_node(kind);
    }

    // The generated visitors visit the sibling `this_param` immediately before
    // `FormalParameters`. Its span belongs inside the parentheses, alongside the other items.
    fn visit_ts_this_parameter(&mut self, it: &TSThisParameter<'a>) {
        self.pending_this_param = Some(self.alloc(it));
    }

    fn visit_formal_parameter_list(&mut self, items: &ArenaVec<'a, FormalParameter<'a>>) {
        if let Some(this_param) = self.pending_this_param.take() {
            walk::walk_ts_this_parameter(self, this_param);
        }
        walk::walk_formal_parameter_list(self, items);
    }

    fn visit_binding_property(&mut self, it: &BindingProperty<'a>) {
        if !it.shorthand {
            return walk::walk_binding_property(self, it);
        }
        let kind = AstKind::BindingProperty(self.alloc(it));
        self.enter_node(kind);
        self.visit_binding_pattern(&it.value);
        self.leave_node(kind);
    }

    // Decorators before `export` precede the statement's span, so they are visited before it.
    fn visit_statement(&mut self, it: &Statement<'a>) {
        if self.depth == self.frames.last().unwrap().depth {
            let statement = it.node_id();
            for decorator in decorators_before(it) {
                if self.decorator_before_statement(decorator, statement) {
                    self.visit_decorator(decorator);
                }
            }
        }
        if self.enter_enum(it.node_id(), it.span()) {
            walk::walk_statement(self, it);
        }
    }

    prune! {
        visit_expression, walk_expression, Expression;
        visit_binding_pattern, walk_binding_pattern, BindingPattern;
        visit_object_property_kind, walk_object_property_kind, ObjectPropertyKind;
        visit_class_element, walk_class_element, ClassElement;
        visit_jsx_child, walk_jsx_child, JSXChild;
        visit_ts_type, walk_ts_type, TSType;
        visit_ts_signature, walk_ts_signature, TSSignature;
    }
}
