//! 多副本归档根据原成员的提交证明和在途尝试决定如何结清。
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ArchivePhase {
    Waiting,
    Cancelling,
    Cancelled,
    Committed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Settlement {
    Wait,
    Cancel,
    Publish,
}

/// 从同一原归档任务核对的成员进度。
#[derive(Clone, Copy, Debug)]
pub struct MemberProgress {
    pub required: usize,
    pub committed: usize,
    pub unresolved_attempt: bool,
}

impl ArchivePhase {
    /// 取消请求先进入结清阶段，等待原尝试的结果。
    pub fn request_cancellation(&mut self) -> bool {
        if *self != Self::Waiting {
            return false;
        }
        *self = Self::Cancelling;
        true
    }

    /// 存储层在同一事务中执行决策、释放占用并记录终态。
    pub fn settlement(self, progress: MemberProgress) -> Settlement {
        match self {
            Self::Waiting
                if !progress.unresolved_attempt
                    && progress.required != 0
                    && progress.committed == progress.required =>
            {
                Settlement::Publish
            }
            Self::Cancelling if !progress.unresolved_attempt => Settlement::Cancel,
            _ => Settlement::Wait,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publication_requires_every_member_and_no_unresolved_attempt() {
        let progress = |required, committed, unresolved_attempt| MemberProgress {
            required,
            committed,
            unresolved_attempt,
        };
        assert_eq!(
            ArchivePhase::Waiting.settlement(progress(2, 2, false)),
            Settlement::Publish
        );
        for evidence in [
            progress(2, 1, false),
            progress(2, 2, true),
            progress(0, 0, false),
            progress(2, 3, false),
        ] {
            assert_eq!(ArchivePhase::Waiting.settlement(evidence), Settlement::Wait);
        }
    }

    #[test]
    fn cancellation_waits_for_original_attempt_and_precedes_publication() {
        let mut phase = ArchivePhase::Waiting;
        let mut progress = MemberProgress {
            required: 2,
            committed: 1,
            unresolved_attempt: true,
        };
        assert!(phase.request_cancellation());
        assert!(!phase.request_cancellation());
        assert_eq!(phase.settlement(progress), Settlement::Wait);
        progress.committed = 2;
        progress.unresolved_attempt = false;
        assert_eq!(phase.settlement(progress), Settlement::Cancel);
        for mut terminal in [ArchivePhase::Cancelled, ArchivePhase::Committed] {
            assert!(!terminal.request_cancellation());
            assert_eq!(terminal.settlement(progress), Settlement::Wait);
        }
    }
}
