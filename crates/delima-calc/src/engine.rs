//! Pure expression engine, memory register and calculation history.
//!
//! The engine is independent of GTK so it can be unit-tested directly and
//! reused by the UI. Grammar, lowest to highest precedence:
//!
//! ```text
//! expression := additive
//! additive   := multiplicative (('+' | '-') multiplicative)*
//! multiplicative := unary (('*' | '×' | '/' | '÷' | 'mod') unary
//!                          | unary /* implicit multiplication */)*
//! unary      := ('+' | '-') unary | power
//! power      := postfix ('^' unary)?        // right-associative
//! postfix    := primary ('!' | '%')*
//! primary    := NUMBER | constant | function '(' expression ')' | '(' expression ')'
//! ```
//!
//! `%` is postfix percent: `50%` is `0.5`; after `+` or `-` it is relative to
//! the left operand (`200 + 10%` is `220`, `200 - 10%` is `180`). Binary
//! modulo is spelled `mod`. Unary minus binds looser than `^` (`-2^2 = -4`).
//! Trig functions honour [`AngleMode`] (DEG/RAD).

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Angle unit used by the trigonometric functions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AngleMode {
    /// Degrees: input to sin/cos/tan and output of asin/acos/atan.
    #[default]
    Degrees,
    /// Radians.
    Radians,
}

impl AngleMode {
    /// Short label shown by the UI toggle.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Degrees => "DEG",
            Self::Radians => "RAD",
        }
    }
}

/// Calculator layout mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CalculatorMode {
    /// Everyday four-function keypad.
    #[default]
    Basic,
    /// Adds scientific functions, constants and postfix operators.
    Scientific,
}

impl CalculatorMode {
    /// Label shown by the UI mode toggle.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Scientific => "Scientific",
        }
    }
}

/// Evaluation failure with a user-facing description.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalcError {
    /// No expression was entered.
    Empty,
    /// A character outside the expression language was found.
    InvalidCharacter(char),
    /// A token appeared where the parser did not expect it.
    UnexpectedToken(String),
    /// The expression ended in the middle of an operator or function call.
    UnexpectedEnd,
    /// Parentheses are unbalanced or an unmatched `)` was closed.
    UnmatchedParen,
    /// A constant or function name is not known.
    UnknownIdentifier(String),
    /// Division or modulo by zero, or `0` raised to a negative power.
    DivisionByZero,
    /// A function received an argument outside its real domain.
    DomainError(String),
    /// The result is not representable as a finite `f64`.
    Overflow,
}

impl fmt::Display for CalcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("Empty expression"),
            Self::InvalidCharacter(character) => {
                write!(f, "Invalid character '{character}'")
            }
            Self::UnexpectedToken(token) => write!(f, "Unexpected token '{token}'"),
            Self::UnexpectedEnd => f.write_str("Incomplete expression"),
            Self::UnmatchedParen => f.write_str("Unmatched parenthesis"),
            Self::UnknownIdentifier(name) => write!(f, "Unknown name '{name}'"),
            Self::DivisionByZero => f.write_str("Division by zero"),
            Self::DomainError(message) => write!(f, "Domain error: {message}"),
            Self::Overflow => f.write_str("Overflow"),
        }
    }
}

impl std::error::Error for CalcError {}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Number(f64),
    Ident(String),
    Plus,
    Minus,
    Star,
    Slash,
    Mod,
    Caret,
    Percent,
    Bang,
    LParen,
    RParen,
    End,
}

impl Token {
    fn describe(&self) -> String {
        match self {
            Self::Number(value) => format_number(*value),
            Self::Ident(name) => name.clone(),
            Self::Plus => "+".to_string(),
            Self::Minus => "-".to_string(),
            Self::Star => "*".to_string(),
            Self::Slash => "/".to_string(),
            Self::Mod => "mod".to_string(),
            Self::Caret => "^".to_string(),
            Self::Percent => "%".to_string(),
            Self::Bang => "!".to_string(),
            Self::LParen => "(".to_string(),
            Self::RParen => ")".to_string(),
            Self::End => "end of expression".to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnaryOp {
    Plus,
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Debug, PartialEq)]
enum Expr {
    Number(f64),
    Constant(f64),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    Percent(Box<Expr>),
    Factorial(Box<Expr>),
    Call {
        name: String,
        arg: Box<Expr>,
    },
}

fn tokenize(input: &str) -> Result<Vec<Token>, CalcError> {
    let chars: Vec<char> = input.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '0'..='9' => {
                let (value, next) = lex_number(&chars, i)?;
                tokens.push(Token::Number(value));
                i = next;
            }
            '.' if chars.get(i + 1).is_some_and(char::is_ascii_digit) => {
                let (value, next) = lex_number(&chars, i)?;
                tokens.push(Token::Number(value));
                i = next;
            }
            '+' => {
                tokens.push(Token::Plus);
                i += 1;
            }
            '-' | '−' => {
                tokens.push(Token::Minus);
                i += 1;
            }
            '*' | '×' => {
                tokens.push(Token::Star);
                i += 1;
            }
            '/' | '÷' => {
                tokens.push(Token::Slash);
                i += 1;
            }
            '^' => {
                tokens.push(Token::Caret);
                i += 1;
            }
            '%' => {
                tokens.push(Token::Percent);
                i += 1;
            }
            '!' => {
                tokens.push(Token::Bang);
                i += 1;
            }
            '(' => {
                tokens.push(Token::LParen);
                i += 1;
            }
            ')' => {
                tokens.push(Token::RParen);
                i += 1;
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                i += 1;
                while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                    i += 1;
                }
                let name: String = chars[start..i]
                    .iter()
                    .flat_map(|character| character.to_lowercase())
                    .collect();
                if name == "mod" {
                    tokens.push(Token::Mod);
                } else {
                    tokens.push(Token::Ident(name));
                }
            }
            other => return Err(CalcError::InvalidCharacter(other)),
        }
    }
    tokens.push(Token::End);
    Ok(tokens)
}

fn lex_number(chars: &[char], start: usize) -> Result<(f64, usize), CalcError> {
    let mut i = start;
    while i < chars.len() && chars[i].is_ascii_digit() {
        i += 1;
    }
    if i < chars.len() && chars[i] == '.' {
        i += 1;
        while i < chars.len() && chars[i].is_ascii_digit() {
            i += 1;
        }
    }
    if i < chars.len() && (chars[i] == 'e' || chars[i] == 'E') {
        let mut j = i + 1;
        if j < chars.len() && (chars[j] == '+' || chars[j] == '-') {
            j += 1;
        }
        let digits_start = j;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        if j > digits_start {
            i = j;
        }
    }
    let text: String = chars[start..i].iter().collect();
    text.parse::<f64>()
        .map(|value| (value, i))
        .map_err(|_| CalcError::InvalidCharacter('?'))
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> &Token {
        self.tokens.get(self.pos).unwrap_or(&Token::End)
    }

    fn advance(&mut self) -> Token {
        let token = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        token
    }

    fn starts_primary(&self) -> bool {
        matches!(
            self.peek(),
            Token::Number(_) | Token::Ident(_) | Token::LParen
        )
    }

    fn parse(mut self) -> Result<Expr, CalcError> {
        if matches!(self.peek(), Token::End) {
            return Err(CalcError::Empty);
        }
        let expr = self.parse_additive()?;
        match self.peek() {
            Token::End => Ok(expr),
            Token::RParen => Err(CalcError::UnmatchedParen),
            other => Err(CalcError::UnexpectedToken(other.describe())),
        }
    }

    fn parse_additive(&mut self) -> Result<Expr, CalcError> {
        let mut left = self.parse_multiplicative()?;
        loop {
            let op = match self.peek() {
                Token::Plus => BinaryOp::Add,
                Token::Minus => BinaryOp::Sub,
                _ => break,
            };
            self.advance();
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, CalcError> {
        let mut left = self.parse_unary()?;
        loop {
            let explicit = match self.peek() {
                Token::Star => Some(BinaryOp::Mul),
                Token::Slash => Some(BinaryOp::Div),
                Token::Mod => Some(BinaryOp::Mod),
                _ => None,
            };
            if let Some(op) = explicit {
                self.advance();
                let right = self.parse_unary()?;
                left = Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                };
                continue;
            }
            if self.starts_primary() {
                let right = self.parse_unary()?;
                left = Expr::Binary {
                    op: BinaryOp::Mul,
                    left: Box::new(left),
                    right: Box::new(right),
                };
                continue;
            }
            break;
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, CalcError> {
        match self.peek() {
            Token::Plus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Plus,
                    expr: Box::new(self.parse_unary()?),
                })
            }
            Token::Minus => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(self.parse_unary()?),
                })
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<Expr, CalcError> {
        let base = self.parse_postfix()?;
        if matches!(self.peek(), Token::Caret) {
            self.advance();
            let exponent = self.parse_unary()?;
            Ok(Expr::Binary {
                op: BinaryOp::Pow,
                left: Box::new(base),
                right: Box::new(exponent),
            })
        } else {
            Ok(base)
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, CalcError> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek() {
                Token::Bang => {
                    self.advance();
                    expr = Expr::Factorial(Box::new(expr));
                }
                Token::Percent => {
                    self.advance();
                    expr = Expr::Percent(Box::new(expr));
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, CalcError> {
        match self.advance() {
            Token::Number(value) => Ok(Expr::Number(value)),
            Token::Ident(name) => {
                if matches!(self.peek(), Token::LParen) {
                    self.advance();
                    if matches!(self.peek(), Token::RParen) {
                        return Err(CalcError::UnexpectedToken(")".to_string()));
                    }
                    let arg = self.parse_additive()?;
                    match self.peek() {
                        Token::RParen => {
                            self.advance();
                            Ok(Expr::Call {
                                name,
                                arg: Box::new(arg),
                            })
                        }
                        Token::End => Err(CalcError::UnmatchedParen),
                        other => Err(CalcError::UnexpectedToken(other.describe())),
                    }
                } else {
                    match name.as_str() {
                        "pi" | "π" => Ok(Expr::Constant(std::f64::consts::PI)),
                        "e" => Ok(Expr::Constant(std::f64::consts::E)),
                        _ => Err(CalcError::UnknownIdentifier(name)),
                    }
                }
            }
            Token::LParen => {
                let inner = self.parse_additive()?;
                match self.peek() {
                    Token::RParen => {
                        self.advance();
                        Ok(inner)
                    }
                    _ => Err(CalcError::UnmatchedParen),
                }
            }
            Token::RParen => Err(CalcError::UnmatchedParen),
            Token::End => Err(CalcError::UnexpectedEnd),
            other => Err(CalcError::UnexpectedToken(other.describe())),
        }
    }
}

fn to_radians(value: f64, mode: AngleMode) -> f64 {
    match mode {
        AngleMode::Degrees => value.to_radians(),
        AngleMode::Radians => value,
    }
}

fn from_radians(value: f64, mode: AngleMode) -> f64 {
    match mode {
        AngleMode::Degrees => value.to_degrees(),
        AngleMode::Radians => value,
    }
}

fn snap_zero(value: f64) -> f64 {
    if value.abs() < 1e-12 { 0.0 } else { value }
}

fn ensure_finite(value: f64) -> Result<f64, CalcError> {
    if value.is_nan() {
        Err(CalcError::DomainError(
            "result is not a real number".to_string(),
        ))
    } else if value.is_infinite() {
        Err(CalcError::Overflow)
    } else {
        Ok(value)
    }
}

fn factorial(value: f64) -> Result<f64, CalcError> {
    if !value.is_finite() {
        return Err(CalcError::Overflow);
    }
    if value < 0.0 || value.fract() != 0.0 {
        return Err(CalcError::DomainError(
            "factorial requires a non-negative integer".to_string(),
        ));
    }
    if value > 170.0 {
        return Err(CalcError::Overflow);
    }
    let n = value as u32;
    let mut result = 1.0_f64;
    for i in 2..=n {
        result *= f64::from(i);
    }
    ensure_finite(result)
}

fn apply_function(name: &str, value: f64, angle: AngleMode) -> Result<f64, CalcError> {
    match name {
        "sqrt" => {
            if value < 0.0 {
                Err(CalcError::DomainError(
                    "square root of a negative number".to_string(),
                ))
            } else {
                Ok(value.sqrt())
            }
        }
        "cbrt" => Ok(value.cbrt()),
        "abs" => Ok(value.abs()),
        "ln" => {
            if value <= 0.0 {
                Err(CalcError::DomainError(
                    "logarithm of a non-positive number".to_string(),
                ))
            } else {
                Ok(value.ln())
            }
        }
        "log10" => {
            if value <= 0.0 {
                Err(CalcError::DomainError(
                    "logarithm of a non-positive number".to_string(),
                ))
            } else {
                Ok(value.log10())
            }
        }
        "sin" => Ok(snap_zero(to_radians(value, angle).sin())),
        "cos" => Ok(snap_zero(to_radians(value, angle).cos())),
        "tan" => {
            let radians = to_radians(value, angle);
            if radians.cos().abs() < 1e-12 {
                Err(CalcError::DomainError(
                    "tan is undefined at this angle".to_string(),
                ))
            } else {
                Ok(snap_zero(radians.tan()))
            }
        }
        "asin" => {
            if !(-1.0..=1.0).contains(&value) {
                Err(CalcError::DomainError(
                    "asin argument must be between -1 and 1".to_string(),
                ))
            } else {
                Ok(from_radians(value.asin(), angle))
            }
        }
        "acos" => {
            if !(-1.0..=1.0).contains(&value) {
                Err(CalcError::DomainError(
                    "acos argument must be between -1 and 1".to_string(),
                ))
            } else {
                Ok(from_radians(value.acos(), angle))
            }
        }
        "atan" => Ok(from_radians(value.atan(), angle)),
        "floor" => Ok(value.floor()),
        "ceil" => Ok(value.ceil()),
        other => Err(CalcError::UnknownIdentifier(other.to_string())),
    }
}

fn eval(expr: &Expr, angle: AngleMode) -> Result<f64, CalcError> {
    let value = match expr {
        Expr::Number(value) | Expr::Constant(value) => *value,
        Expr::Unary { op, expr } => {
            let inner = eval(expr, angle)?;
            match op {
                UnaryOp::Plus => inner,
                UnaryOp::Neg => -inner,
            }
        }
        Expr::Percent(inner) => eval(inner, angle)? / 100.0,
        Expr::Factorial(inner) => factorial(eval(inner, angle)?)?,
        Expr::Call { name, arg } => {
            let argument = eval(arg, angle)?;
            apply_function(name, argument, angle)?
        }
        Expr::Binary { op, left, right } => match op {
            BinaryOp::Add => {
                let left_value = eval(left, angle)?;
                if let Expr::Percent(inner) = right.as_ref() {
                    let ratio = eval(inner, angle)? / 100.0;
                    left_value + left_value * ratio
                } else {
                    left_value + eval(right, angle)?
                }
            }
            BinaryOp::Sub => {
                let left_value = eval(left, angle)?;
                if let Expr::Percent(inner) = right.as_ref() {
                    let ratio = eval(inner, angle)? / 100.0;
                    left_value - left_value * ratio
                } else {
                    left_value - eval(right, angle)?
                }
            }
            BinaryOp::Mul => eval(left, angle)? * eval(right, angle)?,
            BinaryOp::Div => {
                let left_value = eval(left, angle)?;
                let right_value = eval(right, angle)?;
                if right_value == 0.0 {
                    return Err(CalcError::DivisionByZero);
                }
                left_value / right_value
            }
            BinaryOp::Mod => {
                let left_value = eval(left, angle)?;
                let right_value = eval(right, angle)?;
                if right_value == 0.0 {
                    return Err(CalcError::DivisionByZero);
                }
                left_value % right_value
            }
            BinaryOp::Pow => {
                let base = eval(left, angle)?;
                let exponent = eval(right, angle)?;
                if base == 0.0 && exponent < 0.0 {
                    return Err(CalcError::DivisionByZero);
                }
                if base < 0.0 && exponent.fract() != 0.0 {
                    return Err(CalcError::DomainError(
                        "negative base with a fractional exponent".to_string(),
                    ));
                }
                base.powf(exponent)
            }
        },
    };
    ensure_finite(value)
}

fn format_scientific(value: f64) -> String {
    let raw = format!("{value:.10e}");
    let Some((mantissa, exponent)) = raw.split_once('e') else {
        return raw;
    };
    let mut mantissa = mantissa.to_string();
    if mantissa.contains('.') {
        while mantissa.ends_with('0') {
            mantissa.pop();
        }
        if mantissa.ends_with('.') {
            mantissa.pop();
        }
    }
    let exponent_number: i32 = exponent.parse().unwrap_or(0);
    format!("{mantissa}e{exponent_number}")
}

/// Formats an `f64` for the result readout.
///
/// Trims trailing zeros and the decimal point, rounds to twelve significant
/// digits so binary floating-point noise (`0.1 + 0.2`) reads cleanly, and
/// switches to scientific notation outside `[1e-9, 1e15)`.
#[must_use]
pub fn format_number(value: f64) -> String {
    if value.is_nan() {
        return "NaN".to_string();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-Infinity".to_string()
        } else {
            "Infinity".to_string()
        };
    }
    if value == 0.0 {
        return "0".to_string();
    }
    let abs = value.abs();
    if abs >= 1e15 || abs < 1e-9 {
        return format_scientific(value);
    }
    let magnitude = abs.log10().floor() as i32;
    let decimals = (11 - magnitude).clamp(0, 12) as usize;
    let mut text = format!("{value:.decimals$}");
    if text.contains('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
    }
    if text == "-0" {
        "0".to_string()
    } else {
        text
    }
}

/// Evaluates an expression under `angle_mode`.
pub fn evaluate(input: &str, angle_mode: AngleMode) -> Result<f64, CalcError> {
    let tokens = tokenize(input)?;
    let expr = Parser::new(tokens).parse()?;
    let value = eval(&expr, angle_mode)?;
    ensure_finite(value)
}

/// Evaluates and formats an expression for display.
pub fn evaluate_formatted(input: &str, angle_mode: AngleMode) -> Result<String, CalcError> {
    evaluate(input, angle_mode).map(format_number)
}

/// Single memory register (`MC`, `MR`, `M+`, `M-`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Memory {
    value: f64,
}

impl Memory {
    /// Creates an empty register (`0`).
    #[must_use]
    pub fn new() -> Self {
        Self { value: 0.0 }
    }

    /// Current register value.
    #[must_use]
    pub fn value(&self) -> f64 {
        self.value
    }

    /// Whether the register holds zero.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.value == 0.0
    }

    /// `MC`: clears the register to zero.
    pub fn clear(&mut self) {
        self.value = 0.0;
    }

    /// Stores a finite value.
    pub fn set(&mut self, value: f64) -> Result<(), CalcError> {
        self.value = ensure_finite(value)?;
        Ok(())
    }

    /// `M+`: adds a value, keeping the register finite.
    pub fn add(&mut self, value: f64) -> Result<(), CalcError> {
        self.value = ensure_finite(self.value + value)?;
        Ok(())
    }

    /// `M-`: subtracts a value, keeping the register finite.
    pub fn subtract(&mut self, value: f64) -> Result<(), CalcError> {
        self.value = ensure_finite(self.value - value)?;
        Ok(())
    }

    /// `MR`: formatted value for reuse in an expression.
    #[must_use]
    pub fn display(&self) -> String {
        format_number(self.value)
    }
}

/// Maximum number of retained history rows.
pub const HISTORY_LIMIT: usize = 50;

/// One committed calculation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    /// Expression that was evaluated.
    pub expression: String,
    /// Formatted result.
    pub result: String,
    /// Unix timestamp in seconds.
    pub timestamp: u64,
}

impl HistoryEntry {
    /// Builds a history entry.
    #[must_use]
    pub fn new(
        expression: impl Into<String>,
        result: impl Into<String>,
        timestamp: u64,
    ) -> Self {
        Self {
            expression: expression.into(),
            result: result.into(),
            timestamp,
        }
    }
}

/// Current Unix timestamp in seconds.
#[must_use]
pub fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// Newest-first list of the last [`HISTORY_LIMIT`] calculations.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct History {
    entries: Vec<HistoryEntry>,
}

impl History {
    /// Empty history.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }

    /// Entries, newest first.
    #[must_use]
    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    /// Number of stored entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no calculation has been stored.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Pushes a calculation stamped with the current time.
    pub fn push(
        &mut self,
        expression: impl Into<String>,
        result: impl Into<String>,
    ) -> HistoryEntry {
        self.push_at(expression, result, unix_timestamp())
    }

    /// Pushes a calculation with an explicit timestamp.
    pub fn push_at(
        &mut self,
        expression: impl Into<String>,
        result: impl Into<String>,
        timestamp: u64,
    ) -> HistoryEntry {
        let entry = HistoryEntry::new(expression, result, timestamp);
        self.entries.insert(0, entry.clone());
        if self.entries.len() > HISTORY_LIMIT {
            self.entries.truncate(HISTORY_LIMIT);
        }
        entry
    }

    /// Removes every entry.
    pub fn clear(&mut self) {
        self.entries.clear();
    }

    /// Expression of a stored entry, newest first.
    #[must_use]
    pub fn expression_at(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|entry| entry.expression.as_str())
    }

    /// Result of a stored entry, newest first.
    #[must_use]
    pub fn result_at(&self, index: usize) -> Option<&str> {
        self.entries.get(index).map(|entry| entry.result.as_str())
    }
}

/// Complete GTK-free calculator model: expression, live result, memory,
/// history and preferences.
#[derive(Clone, Debug)]
pub struct Calculator {
    expression: String,
    result_text: String,
    result_is_error: bool,
    last_value: Option<f64>,
    angle_mode: AngleMode,
    mode: CalculatorMode,
    memory: Memory,
    history: History,
    history_open: bool,
}

impl Default for Calculator {
    fn default() -> Self {
        Self::new()
    }
}

impl Calculator {
    /// Fresh calculator with DEG angle mode, Basic keypad and empty history.
    #[must_use]
    pub fn new() -> Self {
        Self {
            expression: String::new(),
            result_text: "0".to_string(),
            result_is_error: false,
            last_value: None,
            angle_mode: AngleMode::Degrees,
            mode: CalculatorMode::Basic,
            memory: Memory::new(),
            history: History::new(),
            history_open: false,
        }
    }

    /// Current expression text.
    #[must_use]
    pub fn expression(&self) -> &str {
        &self.expression
    }

    /// Formatted result or error text shown on the readout.
    #[must_use]
    pub fn result_text(&self) -> &str {
        &self.result_text
    }

    /// Whether [`Calculator::result_text`] describes an error.
    #[must_use]
    pub fn result_is_error(&self) -> bool {
        self.result_is_error
    }

    /// Last successfully evaluated value, if any.
    #[must_use]
    pub fn last_value(&self) -> Option<f64> {
        self.last_value
    }

    /// Active angle unit.
    #[must_use]
    pub fn angle_mode(&self) -> AngleMode {
        self.angle_mode
    }

    /// Active keypad layout.
    #[must_use]
    pub fn mode(&self) -> CalculatorMode {
        self.mode
    }

    /// Memory register.
    #[must_use]
    pub fn memory(&self) -> &Memory {
        &self.memory
    }

    /// Calculation history, newest first.
    #[must_use]
    pub fn history(&self) -> &History {
        &self.history
    }

    /// Whether the history pane is open.
    #[must_use]
    pub fn history_open(&self) -> bool {
        self.history_open
    }

    /// Sets the history pane state.
    pub fn set_history_open(&mut self, open: bool) {
        self.history_open = open;
    }

    /// Sets the keypad layout.
    pub fn set_mode(&mut self, mode: CalculatorMode) {
        self.mode = mode;
    }

    /// Switches DEG/RAD and refreshes the live result.
    pub fn set_angle_mode(&mut self, angle_mode: AngleMode) {
        self.angle_mode = angle_mode;
        self.refresh();
    }

    /// Replaces the expression and refreshes the live result.
    pub fn set_expression(&mut self, text: impl Into<String>) {
        self.expression = text.into();
        self.refresh();
    }

    /// Appends text to the expression and refreshes the live result.
    pub fn append(&mut self, text: &str) {
        self.expression.push_str(text);
        self.refresh();
    }

    /// Deletes the last character and refreshes the live result.
    pub fn backspace(&mut self) {
        self.expression.pop();
        self.refresh();
    }

    /// `Escape`: clears the expression, result and last value.
    pub fn clear(&mut self) {
        self.expression.clear();
        self.result_text = "0".to_string();
        self.result_is_error = false;
        self.last_value = None;
    }

    /// Re-evaluates the current expression without committing to history.
    pub fn refresh(&mut self) {
        let trimmed = self.expression.trim();
        if trimmed.is_empty() {
            self.result_text = "0".to_string();
            self.result_is_error = false;
            return;
        }
        match evaluate(trimmed, self.angle_mode) {
            Ok(value) => {
                self.result_text = format_number(value);
                self.result_is_error = false;
            }
            Err(error) => {
                self.result_text = error.to_string();
                self.result_is_error = true;
            }
        }
    }

    /// Records an error on the readout without touching history.
    pub fn set_error(&mut self, error: CalcError) {
        self.result_text = error.to_string();
        self.result_is_error = true;
    }

    /// Evaluates and commits the expression to history on success.
    ///
    /// An empty expression returns [`CalcError::Empty`] and resets the readout
    /// to `0` without recording a history row.
    pub fn evaluate(&mut self) -> Result<String, CalcError> {
        let trimmed = self.expression.trim().to_string();
        if trimmed.is_empty() {
            self.clear();
            return Err(CalcError::Empty);
        }
        match evaluate(&trimmed, self.angle_mode) {
            Ok(value) => {
                let formatted = format_number(value);
                self.result_text = formatted.clone();
                self.result_is_error = false;
                self.last_value = Some(value);
                self.history.push(trimmed, formatted.clone());
                Ok(formatted)
            }
            Err(error) => {
                self.result_text = error.to_string();
                self.result_is_error = true;
                Err(error)
            }
        }
    }

    /// Value of the current expression, or the last result when empty.
    pub fn current_value(&self) -> Result<f64, CalcError> {
        let trimmed = self.expression.trim();
        if trimmed.is_empty() {
            return self.last_value.ok_or(CalcError::Empty);
        }
        evaluate(trimmed, self.angle_mode)
    }

    /// `MC`: clears memory.
    pub fn memory_clear(&mut self) {
        self.memory.clear();
    }

    /// `MR`: formatted memory value.
    #[must_use]
    pub fn memory_recall_text(&self) -> String {
        self.memory.display()
    }

    /// `M+`: adds the current value to memory.
    pub fn memory_add_current(&mut self) -> Result<(), CalcError> {
        let value = self.current_value()?;
        self.memory.add(value)
    }

    /// `M-`: subtracts the current value from memory.
    pub fn memory_subtract_current(&mut self) -> Result<(), CalcError> {
        let value = self.current_value()?;
        self.memory.subtract(value)
    }

    /// Loads a history entry's expression into the editor.
    pub fn reuse_expression(&mut self, index: usize) -> bool {
        let Some(expression) = self.history.expression_at(index).map(str::to_string) else {
            return false;
        };
        self.set_expression(expression);
        true
    }

    /// Appends a history entry's result to the expression.
    pub fn reuse_result(&mut self, index: usize) -> bool {
        let Some(result) = self.history.result_at(index).map(str::to_string) else {
            return false;
        };
        self.append(&result);
        true
    }

    /// Empties history.
    pub fn clear_history(&mut self) {
        self.history.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn eval_deg(input: &str) -> Result<String, CalcError> {
        evaluate_formatted(input, AngleMode::Degrees)
    }

    fn assert_close(input: &str, expected: f64) {
        let value = evaluate(input, AngleMode::Degrees).expect(input);
        assert!(
            (value - expected).abs() < 1e-9,
            "{input}: got {value}, expected {expected}"
        );
    }

    #[test]
    fn precedence_and_parentheses() {
        assert_eq!(eval_deg("2+3*4"), Ok("14".to_string()));
        assert_eq!(eval_deg("(2+3)*4"), Ok("20".to_string()));
        assert_eq!(eval_deg("2*3+4*5"), Ok("26".to_string()));
        assert_eq!(eval_deg("100/5/2"), Ok("10".to_string()));
        assert_eq!(eval_deg("50-10-5"), Ok("35".to_string()));
        assert_eq!(eval_deg("((2+3)*(4-1))^2"), Ok("225".to_string()));
    }

    #[test]
    fn unary_minus_and_power_associativity() {
        assert_eq!(eval_deg("-2^2"), Ok("-4".to_string()));
        assert_eq!(eval_deg("(-2)^2"), Ok("4".to_string()));
        assert_eq!(eval_deg("2^-3"), Ok("0.125".to_string()));
        assert_eq!(eval_deg("2^3^2"), Ok("512".to_string()));
        assert_eq!(eval_deg("5--2"), Ok("7".to_string()));
        assert_eq!(eval_deg("+7"), Ok("7".to_string()));
        assert_eq!(eval_deg("-+3"), Ok("-3".to_string()));
    }

    #[test]
    fn factorial_and_percent() {
        assert_eq!(eval_deg("5!"), Ok("120".to_string()));
        assert_eq!(eval_deg("0!"), Ok("1".to_string()));
        assert_eq!(eval_deg("(2+3)!"), Ok("120".to_string()));
        assert_eq!(eval_deg("3!!"), Ok("720".to_string()));
        assert_eq!(eval_deg("50%"), Ok("0.5".to_string()));
        assert_eq!(eval_deg("200+10%"), Ok("220".to_string()));
        assert_eq!(eval_deg("200-10%"), Ok("180".to_string()));
        assert_eq!(eval_deg("200*10%"), Ok("20".to_string()));
        assert_eq!(eval_deg("200/10%"), Ok("2000".to_string()));
    }

    #[test]
    fn modulo_operator() {
        assert_eq!(eval_deg("17 mod 5"), Ok("2".to_string()));
        assert_eq!(eval_deg("2+10 mod 4"), Ok("4".to_string()));
    }

    #[test]
    fn constants_and_implicit_multiplication() {
        assert_close("pi", std::f64::consts::PI);
        assert_close("2pi", std::f64::consts::TAU);
        assert_close("π", std::f64::consts::PI);
        assert_close("e", std::f64::consts::E);
        assert_eq!(eval_deg("2(3+4)"), Ok("14".to_string()));
        assert_eq!(eval_deg("2sin(30)"), Ok("1".to_string()));
        assert_eq!(eval_deg("3e0"), Ok("3".to_string()));
        assert_eq!(eval_deg("1e3"), Ok("1000".to_string()));
        assert_eq!(eval_deg(".5+0.25"), Ok("0.75".to_string()));
    }

    #[test]
    fn functions_work_in_degrees() {
        assert_close("sqrt(9)", 3.0);
        assert_close("cbrt(-8)", -2.0);
        assert_close("abs(-5)", 5.0);
        assert_close("ln(e)", 1.0);
        assert_close("log10(1000)", 3.0);
        assert_close("floor(2.9)", 2.0);
        assert_close("ceil(2.1)", 3.0);
        assert_eq!(eval_deg("sin(30)"), Ok("0.5".to_string()));
        assert_eq!(eval_deg("cos(60)"), Ok("0.5".to_string()));
        assert_eq!(eval_deg("tan(45)"), Ok("1".to_string()));
        assert_eq!(eval_deg("sin(180)"), Ok("0".to_string()));
        assert_eq!(eval_deg("cos(90)"), Ok("0".to_string()));
        assert_eq!(eval_deg("asin(0.5)"), Ok("30".to_string()));
        assert_eq!(eval_deg("acos(0.5)"), Ok("60".to_string()));
        assert_eq!(eval_deg("atan(1)"), Ok("45".to_string()));
    }

    #[test]
    fn functions_work_in_radians() {
        assert_close_rad("sin(pi/2)", 1.0);
        assert_close_rad("cos(0)", 1.0);
        assert_close_rad("sin(pi)", 0.0);
        assert_close_rad("atan(1)", std::f64::consts::FRAC_PI_4);
        assert_eq!(
            evaluate_formatted("sin(pi/2)", AngleMode::Radians),
            Ok("1".to_string())
        );
        assert_eq!(
            evaluate_formatted("atan(1)", AngleMode::Radians),
            Ok("0.785398163397".to_string())
        );
    }

    fn assert_close_rad(input: &str, expected: f64) {
        let value = evaluate(input, AngleMode::Radians).expect(input);
        assert!(
            (value - expected).abs() < 1e-9,
            "{input}: got {value}, expected {expected}"
        );
    }

    #[test]
    fn unicode_operators_match_ascii() {
        assert_eq!(eval_deg("6×7"), Ok("42".to_string()));
        assert_eq!(eval_deg("84÷2"), Ok("42".to_string()));
        assert_eq!(eval_deg("5−2"), Ok("3".to_string()));
        assert_eq!(eval_deg("2 × (3 + 4)"), Ok("14".to_string()));
    }

    #[test]
    fn division_by_zero_and_domain_errors() {
        assert_eq!(eval_deg("1/0"), Err(CalcError::DivisionByZero));
        assert_eq!(eval_deg("1/(2-2)"), Err(CalcError::DivisionByZero));
        assert_eq!(eval_deg("5 mod 0"), Err(CalcError::DivisionByZero));
        assert_eq!(eval_deg("0^-1"), Err(CalcError::DivisionByZero));
        assert!(matches!(eval_deg("sqrt(-1)"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("ln(0)"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("log10(-5)"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("asin(2)"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("acos(-2)"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("tan(90)"), Err(CalcError::DomainError(_))));
        assert!(matches!(
            eval_deg("(-8)^(1/3)"),
            Err(CalcError::DomainError(_))
        ));
        assert_eq!(
            eval_deg("1/0").unwrap_err().to_string(),
            "Division by zero"
        );
    }

    #[test]
    fn factorial_errors_and_overflow() {
        assert!(matches!(eval_deg("(-1)!"), Err(CalcError::DomainError(_))));
        assert!(matches!(eval_deg("2.5!"), Err(CalcError::DomainError(_))));
        assert_eq!(eval_deg("171!"), Err(CalcError::Overflow));
        assert_eq!(eval_deg("1e308*10"), Err(CalcError::Overflow));
        assert_eq!(eval_deg("10^400"), Err(CalcError::Overflow));
        assert!((evaluate("170!", AngleMode::Degrees).expect("170!")).is_finite());
    }

    #[test]
    fn syntax_errors_are_reported() {
        assert_eq!(eval_deg(""), Err(CalcError::Empty));
        assert_eq!(eval_deg("   "), Err(CalcError::Empty));
        assert_eq!(eval_deg("(1+2"), Err(CalcError::UnmatchedParen));
        assert_eq!(eval_deg("1+2)"), Err(CalcError::UnmatchedParen));
        assert_eq!(eval_deg("sin(30"), Err(CalcError::UnmatchedParen));
        assert_eq!(eval_deg("2+"), Err(CalcError::UnexpectedEnd));
        assert_eq!(
            eval_deg("foo(2)"),
            Err(CalcError::UnknownIdentifier("foo".to_string()))
        );
        assert_eq!(eval_deg("2 @ 3"), Err(CalcError::InvalidCharacter('@')));
        assert_eq!(eval_deg("2 3 +"), Err(CalcError::UnexpectedEnd));
    }

    #[test]
    fn number_formatting_is_clean() {
        assert_eq!(format_number(0.0), "0");
        assert_eq!(format_number(-0.0), "0");
        assert_eq!(format_number(3.0), "3");
        assert_eq!(format_number(3.5), "3.5");
        assert_eq!(format_number(0.1 + 0.2), "0.3");
        assert_eq!(format_number(1.0 / 3.0), "0.333333333333");
        assert_eq!(format_number(2.0 / 3.0), "0.666666666667");
        assert_eq!(format_number(1e20), "1e20");
        assert_eq!(format_number(1.5e-10), "1.5e-10");
        assert_eq!(format_number(1234567.89), "1234567.89");
        assert_eq!(format_number(999.9999999999999), "1000");
        assert_eq!(format_number(f64::NAN), "NaN");
        assert_eq!(format_number(f64::INFINITY), "Infinity");
    }

    #[test]
    fn memory_register_operations() {
        let mut memory = Memory::new();
        assert!(memory.is_empty());
        assert_eq!(memory.display(), "0");
        memory.add(2.5).expect("add");
        assert_eq!(memory.value(), 2.5);
        memory.add(1.5).expect("add");
        assert_eq!(memory.display(), "4");
        memory.subtract(5.0).expect("subtract");
        assert_eq!(memory.display(), "-1");
        assert!(memory.add(f64::INFINITY).is_err());
        assert_eq!(memory.value(), -1.0, "failed op must not mutate");
        memory.clear();
        assert!(memory.is_empty());
        assert_eq!(memory.display(), "0");
    }

    #[test]
    fn history_keeps_last_fifty_newest_first() {
        let mut history = History::new();
        assert!(history.is_empty());
        for index in 0..55u64 {
            history.push_at(format!("{index}+1"), format!("{}", index + 1), index);
        }
        assert_eq!(history.len(), HISTORY_LIMIT);
        let entries = history.entries();
        assert_eq!(entries[0].expression, "54+1");
        assert_eq!(entries[0].result, "55");
        assert_eq!(entries[0].timestamp, 54);
        assert_eq!(entries[49].expression, "5+1");
        assert_eq!(history.expression_at(0), Some("54+1"));
        assert_eq!(history.result_at(0), Some("55"));
        assert_eq!(history.expression_at(50), None);
        history.clear();
        assert!(history.is_empty());
    }

    #[test]
    fn calculator_model_flow() {
        let mut calc = Calculator::new();
        assert_eq!(calc.result_text(), "0");
        assert!(!calc.result_is_error());

        calc.set_expression("2+3*4");
        assert_eq!(calc.result_text(), "14");
        assert_eq!(calc.evaluate(), Ok("14".to_string()));
        assert_eq!(calc.history().len(), 1);
        assert_eq!(calc.history().entries()[0].expression, "2+3*4");
        assert_eq!(calc.history().entries()[0].result, "14");
        assert_eq!(calc.last_value(), Some(14.0));

        calc.set_expression("1/0");
        assert!(calc.result_is_error());
        assert_eq!(calc.result_text(), "Division by zero");
        assert_eq!(calc.evaluate(), Err(CalcError::DivisionByZero));
        assert_eq!(calc.history().len(), 1, "errors are not recorded");

        calc.set_expression("");
        assert_eq!(calc.evaluate(), Err(CalcError::Empty));
        assert_eq!(calc.result_text(), "0");
        assert!(!calc.result_is_error());
    }

    #[test]
    fn calculator_memory_and_reuse_flow() {
        let mut calc = Calculator::new();
        calc.set_expression("6*7");
        calc.memory_add_current().expect("M+");
        assert_eq!(calc.memory().display(), "42");
        assert_eq!(calc.memory_recall_text(), "42");
        calc.set_expression("2");
        calc.memory_subtract_current().expect("M-");
        assert_eq!(calc.memory().display(), "40");
        calc.memory_clear();
        assert!(calc.memory().is_empty());

        calc.set_expression("10+5");
        calc.evaluate().expect("commit");
        assert!(calc.reuse_expression(0));
        assert_eq!(calc.expression(), "10+5");
        calc.clear();
        assert!(calc.reuse_result(0));
        assert_eq!(calc.expression(), "15");
        assert!(!calc.reuse_expression(99));
        assert!(!calc.reuse_result(99));
    }

    #[test]
    fn calculator_angle_mode_refreshes_live_result() {
        let mut calc = Calculator::new();
        calc.set_expression("sin(90)");
        assert_eq!(calc.result_text(), "1");
        calc.set_angle_mode(AngleMode::Radians);
        assert_eq!(calc.angle_mode(), AngleMode::Radians);
        assert_ne!(calc.result_text(), "1");
        calc.set_angle_mode(AngleMode::Degrees);
        assert_eq!(calc.result_text(), "1");
    }
}
