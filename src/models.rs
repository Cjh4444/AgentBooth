//! The models of every installed agent.

/// One model the user can choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Model {
    /// The agent that runs it, as the config names it.
    pub agent: String,
    /// The value its agent is told to set.
    pub id: String,
    pub name: String,
}
