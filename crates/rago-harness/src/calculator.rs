use async_trait::async_trait;
use rago_core::{RagoError, RunContext, TaintLevel, Tool, ToolDefinition, ToolOutput};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_EXPRESSION_BYTES: usize = 1_000;
const MAX_DEPTH: usize = 64;

/// Built-in calculator, so that the model does not have to do arithmetic itself (#155).
/// Results keep 15 significant digits.
#[derive(Debug, Default, Clone, Copy)]
pub struct CalculatorTool;

#[derive(Deserialize)]
struct CalculatorArgs {
    expression: String,
}

#[async_trait]
impl Tool for CalculatorTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "calculator".to_string(),
            description: "Evaluates an arithmetic expression and returns the number. Supports + - * / % ^, parentheses, the constants pi and e, and the functions sqrt, abs, round(x, digits), floor, ceil, ln, log10, exp, min, max, sum and avg. Use '.' for decimals and no thousands separators.".to_string(),
            parameters_schema: json!({
                "type": "object",
                "properties": {
                    "expression": {
                        "type": "string",
                        "description": "For example: round(1250000 * 1.08 / 12, 2)"
                    }
                },
                "required": ["expression"]
            }),
            capabilities: Vec::new(),
            default_taint: TaintLevel::Trusted,
        }
    }

    async fn execute(&self, _ctx: &RunContext, args: Value) -> Result<ToolOutput, RagoError> {
        let invalid = |reason: String| RagoError::InvalidToolArgs {
            tool: "calculator".to_string(),
            reason,
        };
        let args: CalculatorArgs =
            serde_json::from_value(args).map_err(|e| invalid(e.to_string()))?;
        let value = evaluate_expression(&args.expression).map_err(invalid)?;
        Ok(ToolOutput::ok(format_number(value)))
    }
}

/// Evaluates an arithmetic expression. The error is a message meant for the model.
pub fn evaluate_expression(expression: &str) -> Result<f64, String> {
    if expression.len() > MAX_EXPRESSION_BYTES {
        return Err(format!(
            "expression is longer than {MAX_EXPRESSION_BYTES} bytes"
        ));
    }
    let mut parser = Parser {
        src: expression,
        pos: 0,
        depth: 0,
    };
    let value = parser.sum()?;
    if let Some(c) = parser.peek() {
        return Err(format!("unexpected '{c}'"));
    }
    if value.is_finite() {
        Ok(value)
    } else {
        Err("the result is not a finite number (division by zero or overflow)".to_string())
    }
}

fn format_number(value: f64) -> String {
    let rounded: f64 = format!("{value:.14e}").parse().unwrap_or(value);
    // `+ 0.0` turns -0 into 0.
    format!("{}", rounded + 0.0)
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&mut self) -> Option<char> {
        let rest = &self.src[self.pos..];
        let trimmed = rest.trim_start();
        self.pos += rest.len() - trimmed.len();
        trimmed.chars().next()
    }

    fn accept(&mut self, wanted: char) -> bool {
        let found = self.peek() == Some(wanted);
        if found {
            self.pos += wanted.len_utf8();
        }
        found
    }

    fn expect(&mut self, wanted: char) -> Result<(), String> {
        if self.accept(wanted) {
            return Ok(());
        }
        Err(match self.peek() {
            Some(c) => format!("expected '{wanted}' but found '{c}'"),
            None => format!("expected '{wanted}' at the end"),
        })
    }

    fn sum(&mut self) -> Result<f64, String> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("expression is nested too deeply".to_string());
        }
        let mut value = self.product()?;
        loop {
            if self.accept('+') {
                value += self.product()?;
            } else if self.accept('-') || self.accept('−') {
                value -= self.product()?;
            } else {
                self.depth -= 1;
                return Ok(value);
            }
        }
    }

    fn product(&mut self) -> Result<f64, String> {
        let mut value = self.unary()?;
        loop {
            if self.accept('*') || self.accept('×') {
                value *= self.unary()?;
            } else if self.accept('/') || self.accept('÷') {
                value /= self.unary()?;
            } else if self.accept('%') {
                value %= self.unary()?;
            } else {
                return Ok(value);
            }
        }
    }

    fn unary(&mut self) -> Result<f64, String> {
        let mut negative = false;
        loop {
            if self.accept('-') || self.accept('−') {
                negative = !negative;
            } else if !self.accept('+') {
                break;
            }
        }
        let value = self.power()?;
        Ok(if negative { -value } else { value })
    }

    /// `^` binds tighter than a sign on its left and groups to the right: `-2^2` is -4 and `2^3^2`
    /// is 512.
    fn power(&mut self) -> Result<f64, String> {
        let base = self.atom()?;
        if !self.accept('^') {
            return Ok(base);
        }
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("expression is nested too deeply".to_string());
        }
        let exponent = self.unary()?;
        self.depth -= 1;
        Ok(base.powf(exponent))
    }

    fn atom(&mut self) -> Result<f64, String> {
        match self.peek() {
            Some('(') => {
                self.expect('(')?;
                let value = self.sum()?;
                self.expect(')')?;
                Ok(value)
            }
            Some(c) if c.is_ascii_digit() || c == '.' => self.number(),
            Some(c) if c.is_ascii_alphabetic() => self.name(),
            Some(c) => Err(format!("unexpected '{c}'")),
            None => Err("the expression is incomplete".to_string()),
        }
    }

    fn number(&mut self) -> Result<f64, String> {
        let rest = &self.src[self.pos..];
        let bytes = rest.as_bytes();
        let digits = |mut i: usize| {
            while bytes.get(i).is_some_and(u8::is_ascii_digit) {
                i += 1;
            }
            i
        };
        let mut end = digits(0);
        if bytes.get(end) == Some(&b'.') {
            end = digits(end + 1);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent_end = digits(end + 1 + sign);
            if exponent_end > end + 1 + sign {
                end = exponent_end;
            }
        }
        let text = &rest[..end];
        self.pos += end;
        text.parse()
            .map_err(|_| format!("'{text}' is not a number"))
    }

    fn name(&mut self) -> Result<f64, String> {
        let rest = &self.src[self.pos..];
        let end = rest
            .find(|c: char| !c.is_ascii_alphanumeric())
            .unwrap_or(rest.len());
        let name = rest[..end].to_ascii_lowercase();
        self.pos += end;
        if !self.accept('(') {
            return match name.as_str() {
                "pi" => Ok(std::f64::consts::PI),
                "e" => Ok(std::f64::consts::E),
                _ => Err(format!("unknown name '{name}'")),
            };
        }
        let mut args = vec![self.sum()?];
        while self.accept(',') {
            args.push(self.sum()?);
        }
        self.expect(')')?;
        apply_function(&name, &args)
    }
}

fn apply_function(name: &str, args: &[f64]) -> Result<f64, String> {
    let total: f64 = args.iter().sum();
    match (name, args) {
        ("sqrt", [x]) if *x < 0.0 => Err("sqrt of a negative number".to_string()),
        ("sqrt", [x]) => Ok(x.sqrt()),
        ("ln" | "log10", [x]) if *x <= 0.0 => Err("logarithm of a number <= 0".to_string()),
        ("ln", [x]) => Ok(x.ln()),
        ("log10", [x]) => Ok(x.log10()),
        ("exp", [x]) => Ok(x.exp()),
        ("abs", [x]) => Ok(x.abs()),
        ("floor", [x]) => Ok(x.floor()),
        ("ceil", [x]) => Ok(x.ceil()),
        ("round", [x]) => Ok(x.round()),
        ("round", [x, digits]) if (0.0..=15.0).contains(digits) => {
            let scale = 10f64.powf(digits.trunc());
            // 1.005 is stored as 1.00499…, so drop the representation error before rounding.
            let scaled: f64 = format!("{:.14e}", x * scale).parse().unwrap_or(x * scale);
            Ok(scaled.round() / scale)
        }
        ("round", [_, _]) => Err("round() takes 0 to 15 digits".to_string()),
        ("min", _) => Ok(args.iter().copied().fold(f64::INFINITY, f64::min)),
        ("max", _) => Ok(args.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        ("sum", _) => Ok(total),
        #[allow(clippy::cast_precision_loss)]
        ("avg", _) => Ok(total / args.len() as f64),
        ("sqrt" | "ln" | "log10" | "exp" | "abs" | "floor" | "ceil", _) => {
            Err(format!("{name}() takes one argument"))
        }
        _ => Err(format!("unknown function '{name}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluates_with_the_usual_precedence() {
        for (expression, expected) in [
            ("1 + 2 * 3", "7"),
            ("(1 + 2) * 3", "9"),
            ("-2^2", "-4"),
            ("2^3^2", "512"),
            ("2^-1", "0.5"),
            ("10 - 4 - 3", "3"),
            ("7 % 4", "3"),
            ("0.1 + 0.2", "0.3"),
            ("1.5e3 / 3", "500"),
            ("2 × 3 − 1", "5"),
            ("round(1250000 * 1.08 / 12, 2)", "112500"),
            ("round(1.005, 2)", "1.01"),
            ("round(2.5)", "3"),
            ("max(1, 2, sqrt(16))", "4"),
            ("avg(1, 2, 3, 4)", "2.5"),
            ("floor(pi) + ceil(e)", "6"),
            ("0 * -1", "0"),
            ("999999999999 + 1", "1000000000000"),
        ] {
            assert_eq!(
                evaluate_expression(expression).map(format_number).unwrap(),
                expected,
                "{expression}"
            );
        }
    }

    #[test]
    fn rejects_what_it_cannot_evaluate() {
        for expression in [
            "",
            "1 +",
            "(1",
            "1 2",
            "1,250 * 2",
            "1 / 0",
            "sqrt(-1)",
            "system(1)",
            "x",
            "5 € 3",
            "round(1, 99)",
            "10^400",
            &"(".repeat(900),
            &"2^".repeat(400),
            &"1".repeat(1_001),
        ] {
            assert!(evaluate_expression(expression).is_err(), "{expression}");
        }
        // Many signs in a row must not recurse.
        assert!(evaluate_expression(&format!("{}1", "-".repeat(998))).is_ok());
    }
}
