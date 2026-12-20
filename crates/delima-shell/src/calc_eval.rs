//! Safe arithmetic evaluator for the Launcher's inline calculator.
//!
//! The parser is a small recursive-descent evaluator over a fixed grammar:
//!
//! ```text
//! expr    := term (('+' | '-') term)*
//! term    := unary (('*' | '/' | '%') unary)*
//! unary   := ('+' | '-') unary | power
//! power   := primary ('^' unary)?
//! primary := number | '(' expr ')' | 'sqrt' '(' expr ')' | 'pi' | 'e'
//! ```
//!
//! `eval_query` is the Launcher entry point. It deliberately ignores plain
//! words and bare numbers so typing an application name such as `delima-2`
//! never turns into a calculator card.

use std::fmt;

/// A successfully evaluated Launcher calculation.
#[derive(Clone, Debug, PartialEq)]
pub struct CalcResult {
    /// Numeric value before display formatting.
    pub value: f64,
    /// Short human-readable rendering (`42`, `3.5`, `1.4142135624`).
    pub formatted: String,
}

/// Why an expression could not be evaluated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalcError {
    /// No expression was supplied.
    Empty,
    /// A character cannot appear in an arithmetic expression.
    UnexpectedCharacter(char),
    /// The expression ended while an operand, operator or `)` was expected.
    UnexpectedEnd,
    /// An identifier other than `sqrt`, `pi` or `e`.
    UnknownIdentifier(String),
    /// A `(` had no matching `)`.
    MissingCloseParen,
    /// A `)` appeared without a matching `(`.
    UnexpectedCloseParen,
    /// Tokens remained after a complete expression.
    TrailingInput,
    /// Division or remainder by zero.
    DivisionByZero,
    /// The operation produced `NaN` or infinity (e.g. `(-1)^0.5`).
    NonFinite,
    /// Malformed number literal.
    InvalidNumber,
}

impl fmt::Display for CalcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty expression"),
            Self::UnexpectedCharacter(ch) => write!(f, "unexpected character '{ch}'"),
            Self::UnexpectedEnd => f.write_str("unexpected end of expression"),
            Self::UnknownIdentifier(name) => write!(f, "unknown identifier '{name}'"),
            Self::MissingCloseParen => f.write_str("missing closing parenthesis"),
            Self::UnexpectedCloseParen => f.write_str("unexpected closing parenthesis"),
            Self::TrailingInput => f.write_str("unexpected trailing input"),
            Self::DivisionByZero => f.write_str("division by zero"),
            Self::NonFinite => f.write_str("result is not a finite number"),
            Self::InvalidNumber => f.write_str("invalid number"),
        }
    }
}

impl std::error::Error for CalcError {}

/// Evaluates a Launcher query when it clearly looks like arithmetic.
///
/// Non-math queries (application names, bare words, a lone number with no
/// operator/parenthesis/function) return `None` so the Launcher keeps its
/// normal app-search behavior.
#[must_use]
pub fn eval_query(query: &str) -> Option<CalcResult> {
    let trimmed = query.trim();
    if trimmed.is_empty() || !looks_like_calculation(trimmed) {
        return None;
    }
    let value = evaluate(trimmed).ok()?;
    let formatted = format_value(value)?;
    Some(CalcResult { value, formatted })
}

/// Evaluates an arithmetic expression.
pub fn evaluate(expr: &str) -> Result<f64, CalcError> {
    let mut parser = Parser::new(expr);
    parser.skip_whitespace();
    if parser.peek().is_none() {
        return Err(CalcError::Empty);
    }
    let value = parser.parse_expr()?;
    parser.skip_whitespace();
    if parser.peek().is_some() {
        return Err(CalcError::TrailingInput);
    }
    if value.is_finite() {
        Ok(value)
    } else {
        Err(CalcError::NonFinite)
    }
}

/// Formats a finite number without a trailing `.0` or float noise.
#[must_use]
pub fn format_value(value: f64) -> Option<String> {
    if !value.is_finite() {
        return None;
    }
    let value = if value == 0.0 { 0.0 } else { value };
    let abs = value.abs();
    if abs >= 1e15 || (abs > 0.0 && abs < 1e-9) {
        let text = format!("{value:.9e}");
        return Some(trim_exponent_zeroes(text));
    }
    if value.fract().abs() < 1e-12 {
        return Some(format!("{:.0}", value));
    }
    let mut text = format!("{value:.10}");
    if let Some(dot) = text.find('.') {
        while text.ends_with('0') {
            text.pop();
        }
        if text.len() == dot + 1 {
            text.pop();
        }
    }
    if text == "-0" {
        text = "0".to_string();
    }
    Some(text)
}

fn trim_exponent_zeroes(text: String) -> String {
    let Some((mantissa, exponent)) = text.split_once('e') else {
        return text;
    };
    let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
    if exponent.starts_with('-') {
        return format!("{mantissa}e{exponent}");
    }
    let digits = exponent.trim_start_matches('+').trim_start_matches('0');
    if digits.is_empty() {
        format!("{mantissa}e+0")
    } else {
        format!("{mantissa}e+{digits}")
    }
}

/// Whether a query contains an unmistakable arithmetic signal.
///
/// A bare number (`42`) or a word (`firefox`) is not treated as calculation.
/// `delima-2` contains `-`, but it does not parse (unknown identifier), so it
/// still falls through to app search.
fn looks_like_calculation(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("sqrt(")
        || text
            .chars()
            .any(|ch| matches!(ch, '+' | '-' | '*' | '/' | '%' | '^' | '(' | ')'))
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
}

impl Parser {
    fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn skip_whitespace(&mut self) {
        while self.peek().is_some_and(char::is_whitespace) {
            self.pos += 1;
        }
    }

    fn parse_expr(&mut self) -> Result<f64, CalcError> {
        let mut value = self.parse_term()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('+') => {
                    self.advance();
                    value += self.parse_term()?;
                }
                Some('-') => {
                    self.advance();
                    value -= self.parse_term()?;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_term(&mut self) -> Result<f64, CalcError> {
        let mut value = self.parse_unary()?;
        loop {
            self.skip_whitespace();
            match self.peek() {
                Some('*') => {
                    self.advance();
                    value *= self.parse_unary()?;
                }
                Some('/') => {
                    self.advance();
                    let divisor = self.parse_unary()?;
                    if divisor == 0.0 {
                        return Err(CalcError::DivisionByZero);
                    }
                    value /= divisor;
                }
                Some('%') => {
                    self.advance();
                    let divisor = self.parse_unary()?;
                    if divisor == 0.0 {
                        return Err(CalcError::DivisionByZero);
                    }
                    value %= divisor;
                }
                _ => return Ok(value),
            }
        }
    }

    fn parse_unary(&mut self) -> Result<f64, CalcError> {
        self.skip_whitespace();
        match self.peek() {
            Some('+') => {
                self.advance();
                self.parse_unary()
            }
            Some('-') => {
                self.advance();
                Ok(-self.parse_unary()?)
            }
            _ => self.parse_power(),
        }
    }

    fn parse_power(&mut self) -> Result<f64, CalcError> {
        let base = self.parse_primary()?;
        self.skip_whitespace();
        if self.peek() == Some('^') {
            self.advance();
            let exponent = self.parse_unary()?;
            let result = base.powf(exponent);
            if result.is_finite() {
                Ok(result)
            } else {
                Err(CalcError::NonFinite)
            }
        } else {
            Ok(base)
        }
    }

    fn parse_primary(&mut self) -> Result<f64, CalcError> {
        self.skip_whitespace();
        match self.peek() {
            None => Err(CalcError::UnexpectedEnd),
            Some('(') => {
                self.advance();
                let value = self.parse_expr()?;
                self.skip_whitespace();
                match self.advance() {
                    Some(')') => Ok(value),
                    Some(_) => Err(CalcError::TrailingInput),
                    None => Err(CalcError::MissingCloseParen),
                }
            }
            Some(')') => Err(CalcError::UnexpectedCloseParen),
            Some(ch) if ch.is_ascii_digit() || ch == '.' => self.parse_number(),
            Some(ch) if ch.is_ascii_alphabetic() => self.parse_identifier(),
            Some(ch) => Err(CalcError::UnexpectedCharacter(ch)),
        }
    }

    fn parse_number(&mut self) -> Result<f64, CalcError> {
        let start = self.pos;
        let mut saw_digit = false;
        let mut saw_dot = false;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_digit() {
                saw_digit = true;
                self.pos += 1;
            } else if ch == '.' && !saw_dot {
                saw_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            return Err(CalcError::InvalidNumber);
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        text.parse::<f64>().map_err(|_| CalcError::InvalidNumber)
    }

    fn parse_identifier(&mut self) -> Result<f64, CalcError> {
        let start = self.pos;
        while self.peek().is_some_and(|ch| ch.is_ascii_alphabetic()) {
            self.pos += 1;
        }
        let name: String = self.chars[start..self.pos].iter().collect();
        match name.to_ascii_lowercase().as_str() {
            "pi" => Ok(std::f64::consts::PI),
            "e" => Ok(std::f64::consts::E),
            "sqrt" => {
                self.skip_whitespace();
                if self.peek() != Some('(') {
                    return Err(CalcError::UnknownIdentifier(name));
                }
                self.advance();
                let value = self.parse_expr()?;
                self.skip_whitespace();
                match self.advance() {
                    Some(')') => {
                        if value < 0.0 {
                            Err(CalcError::NonFinite)
                        } else {
                            Ok(value.sqrt())
                        }
                    }
                    _ => Err(CalcError::MissingCloseParen),
                }
            }
            _ => Err(CalcError::UnknownIdentifier(name)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(query: &str) -> CalcResult {
        eval_query(query).unwrap_or_else(|| panic!("expected a calculation for {query:?}"))
    }

    fn value(query: &str) -> f64 {
        result(query).value
    }

    #[test]
    fn precedence_and_associativity_are_standard() {
        assert_eq!(value("2+3*4"), 14.0);
        assert_eq!(value("2*3+4"), 10.0);
        assert_eq!(value("10-4-3"), 3.0);
        assert_eq!(value("20/5/2"), 2.0);
        assert_eq!(value("17 % 5"), 2.0);
        assert_eq!(value("2^3^2"), 512.0);
        assert_eq!(value("-2^2"), -4.0);
        assert_eq!(value("2^-3"), 0.125);
    }

    #[test]
    fn parentheses_override_precedence_and_nest() {
        assert_eq!(value("(2+3)*4"), 20.0);
        assert_eq!(value("2*(3+(4-1))"), 12.0);
        assert_eq!(value("((((7))))"), 7.0);
        assert_eq!(value("(1.5+2.5)*2"), 8.0);
    }

    #[test]
    fn decimals_constants_and_functions_work() {
        assert_eq!(result("0.1+0.2").formatted, "0.3");
        assert_eq!(result("0.5*4").formatted, "2");
        assert_eq!(result("1/3").formatted, "0.3333333333");
        assert_eq!(result("sqrt(81)").formatted, "9");
        assert_eq!(result("sqrt(2)*sqrt(2)").formatted, "2");
        assert!((value("2*pi") - std::f64::consts::TAU).abs() < 1e-12);
        assert!((value("e^0") - 1.0).abs() < 1e-12);
        assert!((evaluate("pi").unwrap() - std::f64::consts::PI).abs() < 1e-12);
        assert!((evaluate("e").unwrap() - std::f64::consts::E).abs() < 1e-12);
    }

    #[test]
    fn malformed_expressions_are_errors() {
        assert_eq!(evaluate(""), Err(CalcError::Empty));
        assert_eq!(evaluate("2+"), Err(CalcError::UnexpectedEnd));
        assert_eq!(evaluate("(2+3"), Err(CalcError::MissingCloseParen));
        assert_eq!(evaluate("2+3)"), Err(CalcError::TrailingInput));
        assert_eq!(evaluate("@"), Err(CalcError::UnexpectedCharacter('@')));
        assert_eq!(evaluate("2@3"), Err(CalcError::TrailingInput));
        assert_eq!(evaluate("1/0"), Err(CalcError::DivisionByZero));
        assert_eq!(evaluate("5%0"), Err(CalcError::DivisionByZero));
        assert_eq!(
            evaluate("sqrt(-1)"),
            Err(CalcError::NonFinite)
        );
        assert_eq!(evaluate("foo+1"), Err(CalcError::UnknownIdentifier("foo".into())));
        assert!(eval_query("2+").is_none());
        assert!(eval_query("(2+3").is_none());
        assert!(eval_query("1/0").is_none());
    }

    #[test]
    fn app_names_and_bare_numbers_are_not_calculations() {
        for query in [
            "",
            "   ",
            "firefox",
            "delima-2",
            "kde-connect",
            "gtk-4-demo",
            "42",
            "3.14",
            "pi",
            "e",
            "sqrt",
        ] {
            assert!(
                eval_query(query).is_none(),
                "{query:?} must stay an app search query"
            );
        }
    }

    #[test]
    fn whitespace_is_ignored_around_operators() {
        assert_eq!(result("  2 + 2 ").formatted, "4");
        assert_eq!(result("( 1 + 2 ) * 3").formatted, "9");
        assert_eq!(result("sqrt( 16 )").formatted, "4");
    }

    #[test]
    fn formatting_handles_zero_and_negative_zero() {
        assert_eq!(result("0*-1").formatted, "0");
        assert_eq!(format_value(-0.0).as_deref(), Some("0"));
        assert_eq!(format_value(f64::NAN), None);
        assert_eq!(format_value(f64::INFINITY), None);
    }
}
