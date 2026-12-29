use std::sync::Arc;

use async_trait::async_trait;
use rago_core::{Message, Model, ModelRequest, RagoError};
use serde::{Deserialize, Serialize};

/// Generic Agent evaluation test case.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvalCase {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub reference_answer: Option<String>,
    #[serde(default)]
    pub required_keywords: Vec<String>,
    #[serde(default)]
    pub forbidden_keywords: Vec<String>,
}

/// Normalized evaluation score (`0.0..=1.0`) with rationale.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeScore {
    pub case_id: String,
    pub judge_name: String,
    pub score: f64,
    pub passed: bool,
    pub rationale: String,
}

/// Pluggable answer quality judge (supports both zero-LLM deterministic judges and
/// model-agnostic LLM-as-a-Judge using any `Arc<dyn Model>`).
#[async_trait]
pub trait EvalJudge: Send + Sync {
    fn name(&self) -> &str;
    async fn score(&self, case: &EvalCase, actual_output: &str) -> Result<JudgeScore, RagoError>;
}

/// Zero-LLM exact match judge (trimmed, case-insensitive).
#[derive(Debug, Default, Clone, Copy)]
pub struct ExactMatchJudge;

#[async_trait]
impl EvalJudge for ExactMatchJudge {
    fn name(&self) -> &str {
        "exact_match"
    }

    async fn score(&self, case: &EvalCase, actual_output: &str) -> Result<JudgeScore, RagoError> {
        let expected = case.reference_answer.as_deref().unwrap_or_default().trim();
        let matched = expected.eq_ignore_ascii_case(actual_output.trim());
        Ok(JudgeScore {
            case_id: case.id.clone(),
            judge_name: self.name().to_string(),
            score: if matched { 1.0 } else { 0.0 },
            passed: matched,
            rationale: if matched {
                "exact match".to_string()
            } else {
                "output did not match reference".to_string()
            },
        })
    }
}

/// Zero-LLM deterministic keyword rubric judge checking required and forbidden Vietnamese/English terms.
#[derive(Debug, Default, Clone, Copy)]
pub struct KeywordRubricJudge;

#[async_trait]
impl EvalJudge for KeywordRubricJudge {
    fn name(&self) -> &str {
        "keyword_rubric"
    }

    async fn score(&self, case: &EvalCase, actual_output: &str) -> Result<JudgeScore, RagoError> {
        let lower = actual_output.to_lowercase();
        let forbidden_hits: Vec<&String> = case
            .forbidden_keywords
            .iter()
            .filter(|kw| !kw.is_empty() && lower.contains(&kw.to_lowercase()))
            .collect();
        if !forbidden_hits.is_empty() {
            return Ok(JudgeScore {
                case_id: case.id.clone(),
                judge_name: self.name().to_string(),
                score: 0.0,
                passed: false,
                rationale: format!("contained forbidden keywords: {:?}", forbidden_hits),
            });
        }

        if case.required_keywords.is_empty() {
            return Ok(JudgeScore {
                case_id: case.id.clone(),
                judge_name: self.name().to_string(),
                score: 1.0,
                passed: true,
                rationale: "no forbidden terms detected".to_string(),
            });
        }

        let matched = case
            .required_keywords
            .iter()
            .filter(|kw| !kw.is_empty() && lower.contains(&kw.to_lowercase()))
            .count();
        let ratio = matched as f64 / case.required_keywords.len() as f64;
        Ok(JudgeScore {
            case_id: case.id.clone(),
            judge_name: self.name().to_string(),
            score: ratio,
            passed: (ratio - 1.0).abs() < 1e-9,
            rationale: format!(
                "matched {matched}/{} required keywords",
                case.required_keywords.len()
            ),
        })
    }
}

/// Model-agnostic **LLM-as-a-Judge** accepting ANY caller-provided `Arc<dyn Model>`
/// and custom grading rubric. Degrades cleanly if the judge model returns non-JSON output.
pub struct LlmRubricJudge {
    model: Arc<dyn Model>,
    rubric: String,
    pass_threshold: f64,
}

impl LlmRubricJudge {
    pub fn new(model: Arc<dyn Model>, rubric: impl Into<String>) -> Self {
        Self {
            model,
            rubric: rubric.into(),
            pass_threshold: 0.7,
        }
    }

    pub fn with_pass_threshold(mut self, threshold: f64) -> Self {
        self.pass_threshold = threshold.clamp(0.0, 1.0);
        self
    }
}

#[derive(Deserialize)]
struct JudgeJsonResponse {
    score: f64,
    #[serde(default)]
    rationale: String,
}

#[async_trait]
impl EvalJudge for LlmRubricJudge {
    fn name(&self) -> &str {
        "llm_rubric_judge"
    }

    async fn score(&self, case: &EvalCase, actual_output: &str) -> Result<JudgeScore, RagoError> {
        let prompt = format!(
            "Grade the assistant answer using this rubric:\n{}\n\nQuestion:\n{}\n\nReference Answer:\n{}\n\nActual Answer:\n{}\n\nReturn strict JSON: {{\"score\": 0.0..1.0, \"rationale\": \"short explanation\"}}",
            self.rubric,
            case.prompt,
            case.reference_answer.as_deref().unwrap_or("(none)"),
            actual_output
        );
        let req = ModelRequest {
            model_id: self.model.model_id().to_string(),
            instructions: Some(
                "You are an impartial evaluation judge. Respond ONLY with valid JSON.".to_string(),
            ),
            messages: vec![Message::user(prompt)],
            tools: Vec::new(),
            temperature: Some(0.0),
            max_output_tokens: Some(256),
            structured_output: None,
            prompt_cache_key: None,
        };
        let resp = self.model.generate(req).await?;
        let trimmed = resp.text.trim();
        let slice = match (trimmed.find('{'), trimmed.rfind('}')) {
            (Some(s), Some(e)) if s <= e => &trimmed[s..=e],
            _ => trimmed,
        };
        match serde_json::from_str::<JudgeJsonResponse>(slice) {
            Ok(parsed) => {
                let s = parsed.score.clamp(0.0, 1.0);
                Ok(JudgeScore {
                    case_id: case.id.clone(),
                    judge_name: self.name().to_string(),
                    score: s,
                    passed: s >= self.pass_threshold,
                    rationale: parsed.rationale,
                })
            }
            Err(_) => Ok(JudgeScore {
                case_id: case.id.clone(),
                judge_name: self.name().to_string(),
                score: 0.0,
                passed: false,
                rationale: "judge model returned unparseable non-JSON response".to_string(),
            }),
        }
    }
}
