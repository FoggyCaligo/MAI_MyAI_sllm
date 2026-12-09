//! Deterministic diagnostics for an in-progress reasoning stream.
//! This detects recurring character structure only. It never judges meaning,
//! correctness, intent or whether a tool should be used.

use serde::Serialize;
use std::collections::HashSet;
use unicode_general_category::{get_general_category, GeneralCategory};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    InsufficientData,
    Observing,
    OutputProgress,
    ToolAssembly,
    RepetitionSuspected,
    LongUnresolved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RepetitionMode {
    Adjacent,
    LongCycle,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    DiagnosticOnly,
    InterruptAndRetry,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Diagnostic {
    pub status: Status,
    pub thinking_chars: usize,
    pub content_chars: usize,
    pub tool_fragment_count: usize,
    pub tool_call_ready_count: usize,
    pub repetition_mode: Option<RepetitionMode>,
    pub repeat_checks: usize,
    pub recent_similarity: f64,
    pub semantic_validity: &'static str,
    pub action: Action,
}

impl Diagnostic {
    pub fn should_interrupt(&self) -> bool {
        self.status == Status::RepetitionSuspected
            && self.repeat_checks >= 2
            && self.thinking_chars >= 2400
            && self.content_chars == 0
            && self.tool_fragment_count == 0
    }

    pub fn interrupt(mut self) -> Self {
        self.action = Action::InterruptAndRetry;
        self
    }
}

#[derive(Clone, Debug)]
pub struct ReasoningMonitor {
    minimum_check_chars: usize,
    window_chars: usize,
    high_similarity: f64,
    long_unresolved_chars: usize,
    long_cycle_window_chars: usize,
    long_cycle_similarity: f64,
    long_cycle_history_chars: usize,
    last_checked_chars: usize,
    repeat_checks: usize,
    status: Status,
    similarity: f64,
    repetition_mode: Option<RepetitionMode>,
    previous_adjacent_signature: Option<HashSet<Vec<String>>>,
    previous_content_chars: usize,
    previous_ready_calls: usize,
}

impl Default for ReasoningMonitor {
    fn default() -> Self {
        Self {
            minimum_check_chars: 1200,
            window_chars: 240,
            high_similarity: 0.78,
            long_unresolved_chars: 12000,
            long_cycle_window_chars: 480,
            long_cycle_similarity: 0.86,
            long_cycle_history_chars: 16000,
            last_checked_chars: 0,
            repeat_checks: 0,
            status: Status::InsufficientData,
            similarity: 0.0,
            repetition_mode: None,
            previous_adjacent_signature: None,
            previous_content_chars: 0,
            previous_ready_calls: 0,
        }
    }
}

impl ReasoningMonitor {
    #[cfg(test)]
    fn fixture(minimum_check_chars: usize, window_chars: usize) -> Self {
        Self {
            minimum_check_chars,
            window_chars,
            ..Self::default()
        }
    }

    pub fn observe(
        &mut self,
        thinking: &str,
        content_chars: usize,
        tool_fragment_count: usize,
        tool_call_ready_count: usize,
    ) -> Result<Diagnostic, String> {
        let chars = thinking.chars().count();
        if content_chars < self.previous_content_chars
            || tool_call_ready_count < self.previous_ready_calls
        {
            return Err("stream progress counters must be monotonic".into());
        }
        let new_output = content_chars > self.previous_content_chars
            || tool_call_ready_count > self.previous_ready_calls;
        self.previous_content_chars = content_chars;
        self.previous_ready_calls = tool_call_ready_count;
        if new_output {
            self.reset(Status::OutputProgress);
            return Ok(self.snapshot(
                chars,
                content_chars,
                tool_fragment_count,
                tool_call_ready_count,
            ));
        }
        if tool_fragment_count > tool_call_ready_count {
            self.reset(Status::ToolAssembly);
            return Ok(self.snapshot(
                chars,
                content_chars,
                tool_fragment_count,
                tool_call_ready_count,
            ));
        }
        if chars.saturating_sub(self.last_checked_chars) < self.minimum_check_chars
            && self.status != Status::InsufficientData
        {
            return Ok(self.snapshot(
                chars,
                content_chars,
                tool_fragment_count,
                tool_call_ready_count,
            ));
        }
        self.last_checked_chars = chars;

        let tail: String = thinking
            .chars()
            .rev()
            .take(self.long_cycle_history_chars)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        let units = character_units(&tail);
        let width = self.window_chars;
        let nearby = if units.len() >= width * 3 {
            let latest = shingles(&units[units.len() - width..], 5);
            let previous = shingles(&units[units.len() - 2 * width..units.len() - width], 5);
            let older = shingles(&units[units.len() - 3 * width..units.len() - 2 * width], 5);
            similarity(&latest, &previous).min(similarity(&latest, &older))
        } else {
            0.0
        };
        let long_period = long_cycle_similarity(
            &units,
            self.long_cycle_window_chars,
            self.long_cycle_similarity,
        );
        let matched = if nearby >= self.high_similarity {
            Some(RepetitionMode::Adjacent)
        } else if long_period >= self.long_cycle_similarity {
            Some(RepetitionMode::LongCycle)
        } else {
            None
        };
        self.similarity = match matched {
            Some(RepetitionMode::Adjacent) => nearby,
            Some(RepetitionMode::LongCycle) => long_period,
            None => 0.0,
        };
        match matched {
            Some(RepetitionMode::Adjacent) => {
                let signature_size = width.min((width / 4).max(8));
                let signature = shingles(&units[units.len() - width..], signature_size);
                let stable = self.repetition_mode == Some(RepetitionMode::Adjacent)
                    && self
                        .previous_adjacent_signature
                        .as_ref()
                        .is_some_and(|previous| {
                            similarity(&signature, previous) >= self.high_similarity
                        });
                self.repeat_checks = if stable { self.repeat_checks + 1 } else { 1 };
                self.previous_adjacent_signature = Some(signature);
            }
            Some(RepetitionMode::LongCycle) => {
                self.repeat_checks = if self.repetition_mode == matched {
                    self.repeat_checks + 1
                } else {
                    1
                };
                self.previous_adjacent_signature = None;
            }
            None => {
                self.repeat_checks = 0;
                self.previous_adjacent_signature = None;
            }
        }
        self.repetition_mode = matched;
        self.status = if self.repeat_checks >= 2 {
            Status::RepetitionSuspected
        } else if chars >= self.long_unresolved_chars {
            Status::LongUnresolved
        } else if chars >= self.minimum_check_chars {
            Status::Observing
        } else {
            Status::InsufficientData
        };
        Ok(self.snapshot(
            chars,
            content_chars,
            tool_fragment_count,
            tool_call_ready_count,
        ))
    }

    fn reset(&mut self, status: Status) {
        self.repeat_checks = 0;
        self.status = status;
        self.similarity = 0.0;
        self.repetition_mode = None;
        self.previous_adjacent_signature = None;
    }

    fn snapshot(
        &self,
        thinking_chars: usize,
        content_chars: usize,
        tool_fragment_count: usize,
        tool_call_ready_count: usize,
    ) -> Diagnostic {
        Diagnostic {
            status: self.status,
            thinking_chars,
            content_chars,
            tool_fragment_count,
            tool_call_ready_count,
            repetition_mode: self.repetition_mode,
            repeat_checks: self.repeat_checks,
            recent_similarity: (self.similarity * 1000.0).round() / 1000.0,
            semantic_validity: "not_assessed",
            action: Action::DiagnosticOnly,
        }
    }
}

fn character_units(text: &str) -> Vec<String> {
    let mut units: Vec<String> = Vec::new();
    let mut joining = false;
    for character in text.nfc().flat_map(char::to_lowercase) {
        let category = get_general_category(character);
        if character.is_whitespace() || (is_ignored(category) && character != '\u{200d}') {
            joining = false;
            continue;
        }
        let mark = matches!(
            category,
            GeneralCategory::EnclosingMark
                | GeneralCategory::NonspacingMark
                | GeneralCategory::SpacingMark
        ) || matches!(character, '\u{fe0e}' | '\u{fe0f}');
        if !units.is_empty() && (mark || joining || character == '\u{200d}') {
            units.last_mut().expect("nonempty units").push(character);
        } else if character != '\u{200d}' {
            units.push(character.to_string());
        }
        joining = character == '\u{200d}';
    }
    units
}

fn is_ignored(category: GeneralCategory) -> bool {
    matches!(
        category,
        GeneralCategory::ClosePunctuation
            | GeneralCategory::ConnectorPunctuation
            | GeneralCategory::Control
            | GeneralCategory::DashPunctuation
            | GeneralCategory::FinalPunctuation
            | GeneralCategory::Format
            | GeneralCategory::InitialPunctuation
            | GeneralCategory::LineSeparator
            | GeneralCategory::OpenPunctuation
            | GeneralCategory::OtherPunctuation
            | GeneralCategory::ParagraphSeparator
            | GeneralCategory::PrivateUse
            | GeneralCategory::SpaceSeparator
            | GeneralCategory::Surrogate
            | GeneralCategory::Unassigned
    )
}

fn shingles(units: &[String], size: usize) -> HashSet<Vec<String>> {
    if units.len() < size {
        return HashSet::new();
    }
    units.windows(size).map(<[String]>::to_vec).collect()
}

fn similarity(a: &HashSet<Vec<String>>, b: &HashSet<Vec<String>>) -> f64 {
    a.intersection(b).count() as f64 / a.len().min(b.len()).max(1) as f64
}

fn long_cycle_similarity(units: &[String], window: usize, threshold: f64) -> f64 {
    if units.len() < window * 3 {
        return 0.0;
    }
    let latest = shingles(&units[units.len() - window..], 5);
    if latest.len() < window / 4 {
        return 0.0;
    }
    let step = (window / 8).max(1);
    let mut matches = Vec::new();
    for end in (window..=units.len() - window).step_by(step) {
        let candidate = shingles(&units[end - window..end], 5);
        let score = similarity(&latest, &candidate);
        if score >= threshold {
            matches.push((end, score));
        }
    }
    for (index, (first_end, first_score)) in matches.iter().enumerate() {
        for (second_end, second_score) in matches.iter().skip(index + 1) {
            if second_end - first_end >= window {
                return first_score.min(*second_score);
            }
        }
    }
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_repetition_in_space_and_non_space_languages() {
        for phrase in [
            "ตรวจสอบข้อมูลอีกครั้งและเปรียบเทียบผลลัพธ์",
            "最新情報を調べて確認し直す必要がある",
            "再次检查资料并且验证这个结论是否正确",
            "근거를 다시 확인하고 결과를 검증해야 한다",
        ] {
            let mut monitor = ReasoningMonitor::fixture(30, 40);
            let mut result = None;
            for count in 1..18 {
                result = Some(monitor.observe(&phrase.repeat(count), 0, 0, 0).unwrap());
            }
            let result = result.unwrap();
            assert_eq!(result.status, Status::RepetitionSuspected, "{phrase}");
            assert!(result.recent_similarity >= 0.78);
            assert_eq!(result.semantic_validity, "not_assessed");
        }
    }

    #[test]
    fn answer_and_tool_progress_reset_repetition() {
        let mut monitor = ReasoningMonitor::fixture(30, 40);
        let phrase = "ตรวจสอบข้อมูลและเปรียบเทียบผลลัพธ์";
        for count in 1..15 {
            monitor.observe(&phrase.repeat(count), 0, 0, 0).unwrap();
        }
        let assembling = monitor.observe(&phrase.repeat(15), 0, 1, 0).unwrap();
        assert_eq!(assembling.status, Status::ToolAssembly);
        let ready = monitor.observe(&phrase.repeat(15), 0, 1, 1).unwrap();
        assert_eq!(ready.status, Status::OutputProgress);
        let content = monitor.observe(&phrase.repeat(16), 5, 1, 1).unwrap();
        assert_eq!(content.status, Status::OutputProgress);
    }

    #[test]
    fn varied_reasoning_is_not_classified_as_repetition() {
        let mut monitor = ReasoningMonitor::fixture(100, 80);
        let mut history = String::new();
        let mut result = None;
        for index in 0..18_u64 {
            let distinct = (index.wrapping_mul(0x9e3779b97f4a7c15)).rotate_left(index as u32);
            history.push_str(&format!(
                "근거를 검토하고 다음 단계 {index}로 진행한다 {distinct:016x} {}. ",
                !distinct
            ));
            result = Some(monitor.observe(&history, 0, 0, 0).unwrap());
        }
        assert_ne!(result.unwrap().status, Status::RepetitionSuspected);
    }

    #[test]
    fn long_unresolved_is_diagnostic_only() {
        let mut monitor = ReasoningMonitor {
            minimum_check_chars: 100,
            window_chars: 40,
            long_unresolved_chars: 1500,
            ..ReasoningMonitor::default()
        };
        let thought = (0..280)
            .map(|index| format!("distinct_{index}"))
            .collect::<Vec<_>>()
            .join(" ");
        let result = monitor.observe(&thought, 0, 0, 0).unwrap();
        assert_eq!(result.status, Status::LongUnresolved);
        assert_eq!(result.action, Action::DiagnosticOnly);
    }

    #[test]
    fn long_cycle_with_small_surface_changes_is_detected() {
        let mut monitor = ReasoningMonitor {
            minimum_check_chars: 150,
            window_chars: 100,
            long_cycle_window_chars: 320,
            long_cycle_similarity: 0.80,
            ..ReasoningMonitor::default()
        };
        let cycle = concat!(
            "사용자의 요청을 검토한다. 자동 재시작 도구가 존재하는지 확인해야 한다. ",
            "프로세스를 종료하면 현재 실행 세션도 끝난다. ",
            "하지만 재시작을 관리하는 외부 프로세스가 있을 수도 있다. ",
            "다시 사용자 의도를 검토해 보자. ",
            "모델의 권한과 도구 목록을 확인하려는 판단을 반복한다. ",
            "사용자가 실제로 요구한 것은 시스템을 업데이트한 다음 다시 실행하는 것이다. ",
            "이 판단을 조금 다르게 정리한 뒤 최초의 질문으로 돌아간다. "
        );
        let mut result = None;
        for count in 1..9 {
            let text = (0..count)
                .map(|index| format!("{cycle} 반복 번호 {index}의 결론을 다시 판단한다. "))
                .collect::<String>();
            result = Some(monitor.observe(&text, 0, 0, 0).unwrap());
        }
        let result = result.unwrap();
        assert_eq!(result.status, Status::RepetitionSuspected);
        assert_eq!(result.repetition_mode, Some(RepetitionMode::LongCycle));
    }

    #[test]
    fn unicode_combining_forms_produce_the_same_units() {
        let phrase = "한글 café ภาษาไทย";
        assert_eq!(
            character_units(phrase),
            character_units(&phrase.nfd().collect::<String>())
        );
        assert_eq!(character_units("กิ"), vec!["กิ"]);
    }
}
