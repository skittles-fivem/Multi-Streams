//! Named moments between two things that change the disk, for the tests that stop the app at every
//! one of them. In the app itself there is nothing here.

#[cfg(not(test))]
#[inline(always)]
pub(crate) fn step(_name: &'static str) {}

#[cfg(test)]
pub(crate) use testing::step;

#[cfg(test)]
pub(crate) mod testing {
    use std::sync::OnceLock;

    type OnStep = Box<dyn Fn(&'static str) + Send + Sync>;

    static ON_STEP: OnceLock<OnStep> = OnceLock::new();

    /// Only for a process started to be killed: it holds for the whole process.
    pub fn on_step(call: impl Fn(&'static str) + Send + Sync + 'static) {
        assert!(ON_STEP.set(Box::new(call)).is_ok());
    }

    pub fn step(name: &'static str) {
        if let Some(call) = ON_STEP.get() {
            call(name);
        }
    }
}
