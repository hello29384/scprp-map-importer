//! Scope analysis for Lua source: a recursive-descent parser over the
//! significant tokens that records, for every name, which local declaration it
//! refers to (or that it is a global).
//!
//! It doesn't build an AST; the renamer only needs bindings and visibility
//! ranges. Expression precedence is irrelevant to name resolution, so
//! expressions are parsed as a flat operand/operator chain. Anything outside
//! the supported grammar (Lua 5.1 plus `goto`/labels, `//`, bitwise ops) is an
//! error, so a construct we don't understand (e.g. Luau `+=` or type
//! annotations) is never silently mangled.

use crate::lexer::{is_keyword, Kind, Token};
use std::collections::HashSet;

pub struct Decl {
    /// Token index from which the local is visible.
    pub vis_start: usize,
    /// Token index (exclusive) where its enclosing scope ends.
    pub vis_end: usize,
    /// Token indices that read (not declare or assign) this local.
    pub refs: Vec<usize>,
    /// Token indices that assign to this local. Renaming must update these
    /// too, but an assignment is not a read for name-priority purposes.
    pub writes: Vec<usize>,
    /// The implicit `self` of a `function a:b()` method: it has no declaring
    /// token and must keep its name.
    pub implicit: bool,
}

pub struct Analysis {
    /// Per significant token: the local it declares or refers to.
    pub binding: Vec<Option<usize>>,
    /// Locals, in declaration order.
    pub decls: Vec<Decl>,
    /// Every name used as a global.
    pub globals: HashSet<String>,
    /// Tokens that can be removed without changing the program: statement
    /// `;` separators and `= nil, nil` local initialisers.
    pub drop: HashSet<usize>,
    /// Statements starting with `(` that need a `;` before them once newlines
    /// are gone (otherwise they'd parse as a call on the previous statement).
    pub semi_before: HashSet<usize>,
}

pub fn analyze(t: &[Token]) -> Result<Analysis, String> {
    let mut p = Parser {
        t,
        i: 0,
        scopes: vec![Vec::new()],
        last_base: None,
        a: Analysis {
            binding: vec![None; t.len()],
            decls: Vec::new(),
            globals: HashSet::new(),
            drop: HashSet::new(),
            semi_before: HashSet::new(),
        },
    };
    p.block()?;
    if p.i < t.len() {
        return Err(p.err("expected end of input"));
    }
    p.close_scope();
    Ok(p.a)
}

struct Parser<'a> {
    t: &'a [Token],
    i: usize,
    /// Visible locals per scope, innermost last: (name, decl id).
    scopes: Vec<Vec<(&'a str, usize)>>,
    /// Base name of the last `suffixed()` parsed, for assignment targets.
    last_base: Option<usize>,
    a: Analysis,
}

impl<'a> Parser<'a> {
    /// Text of the current token, or "" at end of input. String and number
    /// tokens can never equal a keyword or operator, so comparing text alone
    /// is unambiguous.
    fn text(&self) -> &'a str {
        let t: &'a [Token] = self.t;
        t.get(self.i).map_or("", |t| t.text.as_str())
    }

    fn kind(&self) -> Option<Kind> {
        self.t.get(self.i).map(|t| t.kind)
    }

    fn is(&self, s: &str) -> bool {
        self.text() == s
    }

    fn eat(&mut self, s: &str) -> bool {
        let hit = self.is(s);
        if hit {
            self.i += 1;
        }
        hit
    }

    fn expect(&mut self, s: &str) -> Result<(), String> {
        if self.eat(s) {
            Ok(())
        } else {
            Err(self.err(&format!("expected `{s}`")))
        }
    }

    fn err(&self, msg: &str) -> String {
        match self.t.get(self.i) {
            Some(t) => format!("{msg} at token {} (`{}`)", self.i, t.text),
            None => format!("{msg} at end of input"),
        }
    }

    /// Consume a (non-keyword) name and return its token index.
    fn name(&mut self) -> Result<usize, String> {
        if self.kind() == Some(Kind::Name) && !is_keyword(self.text()) {
            self.i += 1;
            Ok(self.i - 1)
        } else {
            Err(self.err("expected a name"))
        }
    }

    fn open_scope(&mut self) {
        self.scopes.push(Vec::new());
    }

    fn close_scope(&mut self) {
        let end = self.i;
        for (_, d) in self.scopes.pop().unwrap_or_default() {
            self.a.decls[d].vis_end = end;
        }
    }

    /// Declare a local visible from `vis_start`. `tok: None` is an implicit
    /// `self`.
    fn declare(&mut self, tok: Option<usize>, vis_start: usize) {
        let t: &'a [Token] = self.t;
        let id = self.a.decls.len();
        self.a.decls.push(Decl {
            vis_start,
            vis_end: usize::MAX,
            refs: Vec::new(),
            writes: Vec::new(),
            implicit: tok.is_none(),
        });
        let name = match tok {
            Some(k) => {
                self.a.binding[k] = Some(id);
                t[k].text.as_str()
            }
            None => "self",
        };
        self.scopes.last_mut().expect("scope").push((name, id));
    }

    /// Bind a name use to the innermost visible local, or record a global.
    /// A write is recorded separately from a read: both are renamed with the
    /// local, but only reads decide which local gets the shortest name.
    fn bind(&mut self, k: usize, write: bool) {
        let name = self.t[k].text.as_str();
        let found = self
            .scopes
            .iter()
            .rev()
            .flat_map(|s| s.iter().rev())
            .find(|(n, _)| *n == name)
            .map(|&(_, d)| d);
        match found {
            Some(d) => {
                self.a.binding[k] = Some(d);
                if write {
                    self.a.decls[d].writes.push(k);
                } else {
                    self.a.decls[d].refs.push(k);
                }
            }
            None => {
                // An undeclared name stays a global whether it is read or
                // written; its spelling must survive renaming unchanged.
                self.a.globals.insert(name.to_string());
            }
        }
    }

    fn resolve(&mut self, k: usize) {
        self.bind(k, false);
    }

    /// Turn a base name already parsed as a read into an assignment write.
    fn as_write(&mut self, k: usize) {
        if let Some(d) = self.a.binding[k] {
            if let Some(at) = self.a.decls[d].refs.iter().position(|&r| r == k) {
                self.a.decls[d].refs.remove(at);
                self.a.decls[d].writes.push(k);
            }
        }
    }

    fn block_end(&self) -> bool {
        matches!(self.text(), "" | "end" | "else" | "elseif" | "until")
    }

    /// A statement-level `;`: droppable unless a `(` follows it.
    fn semi(&mut self) {
        if self.t.get(self.i + 1).map(|t| t.text.as_str()) != Some("(") {
            self.a.drop.insert(self.i);
        }
        self.i += 1;
    }

    fn block(&mut self) -> Result<(), String> {
        let mut first = true;
        while !self.block_end() {
            match self.text() {
                "return" => {
                    self.i += 1;
                    if !self.block_end() && !self.is(";") {
                        self.explist()?;
                    }
                    if self.is(";") {
                        self.semi();
                    }
                    if !self.block_end() {
                        return Err(self.err("expected end of block after `return`"));
                    }
                }
                ";" => self.semi(),
                _ => {
                    if !first && self.is("(") && self.t[self.i - 1].text != ";" {
                        self.a.semi_before.insert(self.i);
                    }
                    self.statement()?;
                    if self.is(";") {
                        self.semi();
                    }
                }
            }
            first = false;
        }
        Ok(())
    }

    fn scoped_block(&mut self) -> Result<(), String> {
        self.open_scope();
        self.block()?;
        self.close_scope();
        Ok(())
    }

    fn statement(&mut self) -> Result<(), String> {
        match self.text() {
            "::" => {
                self.i += 1;
                self.name()?;
                self.expect("::")
            }
            "break" => {
                self.i += 1;
                Ok(())
            }
            "goto" => {
                self.i += 1;
                self.name().map(drop)
            }
            "do" => {
                self.i += 1;
                self.scoped_block()?;
                self.expect("end")
            }
            "while" => {
                self.i += 1;
                self.expr()?;
                self.expect("do")?;
                self.scoped_block()?;
                self.expect("end")
            }
            "repeat" => {
                // The `until` condition can see the body's locals.
                self.i += 1;
                self.open_scope();
                self.block()?;
                self.expect("until")?;
                self.expr()?;
                self.close_scope();
                Ok(())
            }
            "if" => {
                self.i += 1;
                self.expr()?;
                self.expect("then")?;
                self.scoped_block()?;
                while self.eat("elseif") {
                    self.expr()?;
                    self.expect("then")?;
                    self.scoped_block()?;
                }
                if self.eat("else") {
                    self.scoped_block()?;
                }
                self.expect("end")
            }
            "for" => self.for_stat(),
            "function" => {
                self.i += 1;
                let n = self.name()?;
                self.resolve(n);
                let mut method = false;
                loop {
                    if self.eat(".") {
                        self.name()?;
                    } else if self.eat(":") {
                        self.name()?;
                        method = true;
                        break;
                    } else {
                        break;
                    }
                }
                self.funcbody(method)
            }
            "local" => self.local_stat(),
            _ => self.expr_stat(),
        }
    }

    fn for_stat(&mut self) -> Result<(), String> {
        self.i += 1;
        let mut names = vec![self.name()?];
        if self.eat("=") {
            self.expr()?;
            self.expect(",")?;
            self.expr()?;
            if self.eat(",") {
                self.expr()?;
            }
        } else {
            while self.eat(",") {
                names.push(self.name()?);
            }
            self.expect("in")?;
            self.explist()?;
        }
        self.expect("do")?;
        self.open_scope();
        let vis = self.i;
        for n in names {
            self.declare(Some(n), vis);
        }
        self.block()?;
        self.close_scope();
        self.expect("end")
    }

    fn local_stat(&mut self) -> Result<(), String> {
        self.i += 1;
        if self.eat("function") {
            // Visible inside its own body (recursion).
            let n = self.name()?;
            self.declare(Some(n), n);
            return self.funcbody(false);
        }
        let mut names = vec![self.name()?];
        while self.eat(",") {
            names.push(self.name()?);
        }
        if self.is("=") {
            let eq = self.i;
            self.i += 1;
            self.explist()?;
            // Locals start as nil, so `= nil, nil` is redundant.
            let t = self.t;
            if t[eq + 1..self.i]
                .iter()
                .all(|x| x.text == "nil" || x.text == ",")
            {
                self.a.drop.extend(eq..self.i);
            }
        }
        let vis = self.i;
        for n in names {
            self.declare(Some(n), vis);
        }
        Ok(())
    }

    fn funcbody(&mut self, method: bool) -> Result<(), String> {
        self.expect("(")?;
        let mut params = Vec::new();
        if !self.is(")") {
            loop {
                if self.eat("...") {
                    break;
                }
                params.push(self.name()?);
                if !self.eat(",") {
                    break;
                }
            }
        }
        self.expect(")")?;
        self.open_scope();
        let vis = self.i;
        if method {
            self.declare(None, vis);
        }
        for p in params {
            self.declare(Some(p), vis);
        }
        self.block()?;
        self.close_scope();
        self.expect("end")
    }

    fn expr_stat(&mut self) -> Result<(), String> {
        let call = self.suffixed()?;
        if self.is("=") || self.is(",") {
            // The base of each assignment target is a write to an existing
            // local (or to a global), never a new declaration. It still has
            // to be renamed with that local.
            if let Some(k) = self.last_base.take() {
                self.as_write(k);
            }
            while self.eat(",") {
                self.suffixed()?;
                if let Some(k) = self.last_base.take() {
                    self.as_write(k);
                }
            }
            self.expect("=")?;
            self.explist()
        } else if call {
            Ok(())
        } else {
            Err(self.err("expected assignment or call"))
        }
    }

    /// primaryexp { `.` Name | `[` exp `]` | `:` Name args | args }.
    /// Returns whether the last suffix was a call.
    fn suffixed(&mut self) -> Result<bool, String> {
        let base = if self.eat("(") {
            self.expr()?;
            self.expect(")")?;
            None
        } else {
            let n = self.name()?;
            self.resolve(n);
            Some(n)
        };
        let mut call = false;
        loop {
            match self.text() {
                "." => {
                    self.i += 1;
                    self.name()?;
                    call = false;
                }
                "[" => {
                    self.i += 1;
                    self.expr()?;
                    self.expect("]")?;
                    call = false;
                }
                ":" => {
                    self.i += 1;
                    self.name()?;
                    self.args()?;
                    call = true;
                }
                "(" | "{" => {
                    self.args()?;
                    call = true;
                }
                _ if self.kind() == Some(Kind::Str) => {
                    self.i += 1;
                    call = true;
                }
                _ => break,
            }
        }
        // Nested `suffixed()` calls (inside `[...]` or args) may have changed
        // this; the outer base wins once its suffixes are consumed.
        self.last_base = base;
        Ok(call)
    }

    fn args(&mut self) -> Result<(), String> {
        match self.text() {
            "(" => {
                self.i += 1;
                if !self.is(")") {
                    self.explist()?;
                }
                self.expect(")")
            }
            "{" => self.table(),
            _ if self.kind() == Some(Kind::Str) => {
                self.i += 1;
                Ok(())
            }
            _ => Err(self.err("expected call arguments")),
        }
    }

    fn table(&mut self) -> Result<(), String> {
        self.expect("{")?;
        while !self.is("}") {
            if self.eat("[") {
                self.expr()?;
                self.expect("]")?;
                self.expect("=")?;
                self.expr()?;
            } else if self.kind() == Some(Kind::Name)
                && !is_keyword(self.text())
                && self.t.get(self.i + 1).map(|t| t.text.as_str()) == Some("=")
            {
                // `key = value`: the key is a field name, not a variable.
                self.i += 2;
                self.expr()?;
            } else {
                self.expr()?;
            }
            if !self.eat(",") && !self.eat(";") {
                break;
            }
        }
        self.expect("}")
    }

    fn explist(&mut self) -> Result<(), String> {
        self.expr()?;
        while self.eat(",") {
            self.expr()?;
        }
        Ok(())
    }

    fn expr(&mut self) -> Result<(), String> {
        loop {
            while matches!(self.text(), "not" | "-" | "#" | "~") {
                self.i += 1;
            }
            self.simple()?;
            if matches!(
                self.text(),
                "+" | "-" | "*" | "/" | "//" | "%" | "^" | ".." | "==" | "~=" | "<" | "<="
                    | ">" | ">=" | "and" | "or" | "&" | "|" | "~" | "<<" | ">>"
            ) {
                self.i += 1;
            } else {
                return Ok(());
            }
        }
    }

    fn simple(&mut self) -> Result<(), String> {
        match self.text() {
            "nil" | "true" | "false" | "..." => {
                self.i += 1;
                Ok(())
            }
            "function" => {
                self.i += 1;
                self.funcbody(false)
            }
            "{" => self.table(),
            _ if matches!(self.kind(), Some(Kind::Number | Kind::Str)) => {
                self.i += 1;
                Ok(())
            }
            _ => self.suffixed().map(drop),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lexer::{lex, significant};

    fn analysis(src: &str) -> Analysis {
        let tokens = lex(src).unwrap();
        let sig: Vec<Token> = significant(&tokens).into_iter().cloned().collect();
        analyze(&sig).unwrap()
    }

    #[test]
    fn assignment_lhs_binds_to_the_visible_local_not_a_new_declaration() {
        let a = analysis("local x = 1 x = 2 print(x)");
        assert_eq!(a.decls.len(), 1, "an assignment must not declare a local");
        let x = &a.decls[0];
        assert_eq!(x.writes.len(), 1, "`x = 2` is a write");
        assert_eq!(x.refs.len(), 1, "only `print(x)` reads x");
        assert_eq!(a.binding[x.writes[0]], a.binding[x.refs[0]]);
    }

    #[test]
    fn writing_an_undeclared_name_keeps_it_a_global() {
        let a = analysis("x = 1 print(x)");
        assert!(a.decls.is_empty(), "a global write declares no local");
        assert!(a.globals.contains("x"), "the write must keep the global name");
        assert!(a.binding.iter().all(|b| b.is_none()));
    }

    #[test]
    fn multiple_assignment_targets_are_all_writes() {
        let a = analysis("local x, y = 1, 2 x, y = 3, 4 print(x, y)");
        assert_eq!(a.decls.len(), 2);
        assert_eq!(a.decls[0].writes.len(), 1);
        assert_eq!(a.decls[1].writes.len(), 1);
        assert_eq!(a.decls[0].refs.len(), 1);
        assert_eq!(a.decls[1].refs.len(), 1);
    }
}
