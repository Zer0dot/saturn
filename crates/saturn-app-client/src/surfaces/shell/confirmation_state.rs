//! Local intent only; no mutation is admitted until a distinct, delayed confirmation.
#[derive(Clone, Default)]
pub(super) struct Confirmation {
    serial: u64,
    armed: Option<(String, u64)>,
    ready: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Activation {
    Arm(u64),
    Confirm,
    Ignore,
}
impl Confirmation {
    pub fn armed(&self, identity: &str) -> bool {
        self.armed
            .as_ref()
            .is_some_and(|(held, _)| held == identity)
    }
    pub fn ready(&self, identity: &str) -> bool {
        self.armed(identity) && self.ready
    }
    pub fn cancel(&mut self) {
        self.armed = None;
        self.ready = false;
    }
    pub fn elapsed(&mut self, identity: &str, serial: u64) {
        if self
            .armed
            .as_ref()
            .is_some_and(|(id, ticket)| id == identity && *ticket == serial)
        {
            self.ready = true;
        }
    }
    pub fn activate(&mut self, identity: &str, disabled: bool) -> Activation {
        if disabled {
            self.cancel();
            return Activation::Ignore;
        }
        if self.armed(identity) {
            if !self.ready {
                return Activation::Ignore;
            }
            self.cancel();
            return Activation::Confirm;
        }
        self.serial = self.serial.wrapping_add(1);
        self.armed = Some((identity.into(), self.serial));
        self.ready = false;
        Activation::Arm(self.serial)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn first_click_and_rapid_second_click_never_confirm() {
        let mut c = Confirmation::default();
        assert_eq!(c.activate("a", false), Activation::Arm(1));
        assert_eq!(c.activate("a", false), Activation::Ignore);
        assert!(!c.ready("a"));
        c.elapsed("a", 1);
        assert_eq!(c.activate("a", false), Activation::Confirm);
        assert!(!c.armed("a"));
    }
    #[test]
    fn escape_blur_or_old_timer_cannot_arm_a_later_action() {
        let mut c = Confirmation::default();
        c.activate("a", false);
        c.cancel();
        assert_eq!(c.activate("a", false), Activation::Arm(2));
        c.elapsed("a", 1);
        assert!(!c.ready("a"));
        assert_eq!(c.activate("a", false), Activation::Ignore);
    }
    #[test]
    fn changed_identity_or_session_requires_a_fresh_delay() {
        let mut c = Confirmation::default();
        c.activate("user1:a", false);
        c.elapsed("user1:a", 1);
        assert_eq!(c.activate("user2:a", false), Activation::Arm(2));
        assert!(!c.ready("user2:a"));
        c.elapsed("user1:a", 1);
        assert!(!c.ready("user2:a"));
    }
    #[test]
    fn becoming_available_keeps_the_same_armed_identity_until_a_distinct_activation() {
        let mut c = Confirmation::default();
        assert_eq!(c.activate("terminate:a", false), Activation::Arm(1));
        assert!(c.armed("terminate:a"));
        assert!(!c.ready("terminate:a"));
        assert_eq!(c.activate("terminate:a", false), Activation::Ignore);
        c.elapsed("terminate:a", 1);
        assert!(
            c.armed("terminate:a"),
            "availability must not restart the label state"
        );
        assert!(c.ready("terminate:a"));
        assert_eq!(c.activate("terminate:a", false), Activation::Confirm);
        assert!(!c.armed("terminate:a"));
    }
    #[test]
    fn cancelled_or_changed_identity_rejects_every_old_timer() {
        let mut c = Confirmation::default();
        c.activate("terminate:a", false);
        c.cancel();
        c.elapsed("terminate:a", 1);
        assert!(!c.armed("terminate:a"));
        assert!(!c.ready("terminate:a"));
        assert_eq!(c.activate("terminate:b", false), Activation::Arm(2));
        c.elapsed("terminate:a", 1);
        c.elapsed("terminate:b", 1);
        assert!(c.armed("terminate:b"));
        assert!(!c.ready("terminate:b"));
        c.elapsed("terminate:b", 2);
        assert!(c.ready("terminate:b"));
    }
    #[test]
    fn lost_capability_never_confirms() {
        let mut c = Confirmation::default();
        c.activate("a", false);
        c.elapsed("a", 1);
        assert_eq!(c.activate("a", true), Activation::Ignore);
        assert!(!c.armed("a"));
    }
}
