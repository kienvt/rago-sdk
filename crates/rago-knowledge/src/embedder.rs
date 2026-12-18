use std::hash::Hasher;

use ahash::AHasher;
use async_trait::async_trait;
use rago_core::{EmbeddingModel, RagoError};

/// Deterministic, 100% offline feature-hashing embedder (word + char 3-gram L2-normalized vectors).
/// Useful for unit tests, local prototypes, and air-gapped smoke tests without external model weights.
#[derive(Debug, Clone)]
pub struct LocalHashEmbedder {
    dimensions: usize,
}

impl Default for LocalHashEmbedder {
    fn default() -> Self {
        Self::new(128)
    }
}

impl LocalHashEmbedder {
    pub fn new(dimensions: usize) -> Self {
        Self {
            dimensions: dimensions.max(16),
        }
    }

    fn embed_one(&self, text: &str) -> Vec<f32> {
        let mut vec = vec![0.0f32; self.dimensions];
        let lower = text.to_lowercase();

        for word in lower
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
        {
            let idx = hash_to_index(word.as_bytes(), self.dimensions);
            vec[idx] += 2.0;

            let chars: Vec<char> = word.chars().collect();
            if chars.len() >= 3 {
                for tri in chars.windows(3) {
                    let s: String = tri.iter().collect();
                    let tidx = hash_to_index(s.as_bytes(), self.dimensions);
                    vec[tidx] += 0.5;
                }
            }
        }

        let norm = vec.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.0 {
            for v in &mut vec {
                *v /= norm;
            }
        }
        vec
    }
}

fn hash_to_index(bytes: &[u8], dims: usize) -> usize {
    let mut hasher = AHasher::default();
    hasher.write(bytes);
    (hasher.finish() as usize) % dims
}

#[async_trait]
impl EmbeddingModel for LocalHashEmbedder {
    fn provider_id(&self) -> &str {
        "local-hash"
    }

    fn model_id(&self) -> &str {
        "local-hash-v1"
    }

    fn dimensions(&self) -> Option<usize> {
        Some(self.dimensions)
    }

    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, RagoError> {
        Ok(texts.iter().map(|t| self.embed_one(t)).collect())
    }
}
