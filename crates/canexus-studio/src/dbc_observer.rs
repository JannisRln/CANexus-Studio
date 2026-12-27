//! The enabled DBCs as an observer of the Trace, through the same contract as
//! every protocol. A DBC says what a frame is called and what it carries, not
//! whether it is a request or how it went.

use canexus_core::{
    can::CanFrame,
    event::Observed,
    observer::{Info, Meaning, Name, Observer, Role, Status},
};

use crate::{
    dbc_library::DbcSlot,
    j1939_transport::TransferLog,
    trace_format::dbc_message_name,
    trace_profile::{dbc_text, SummaryChoice, SummaryPolicy},
};

pub(crate) const ID: &str = "org.canexus.dbc";

pub(crate) struct DbcObserver<'a> {
    pub(crate) slots: &'a [DbcSlot],
    pub(crate) transfers: Option<&'a TransferLog>,
    pub(crate) summary: SummaryPolicy,
    pub(crate) choices: &'a [SummaryChoice],
}

impl<'a> Observer<'a> for DbcObserver<'a> {
    fn info(&self) -> Info<'a> {
        Info {
            id: ID,
            title: "DBC",
            description: "Message names and signal values from the DBC files of the project.",
        }
    }

    fn observe(&self, event: &Observed<CanFrame>) -> Option<Meaning<'a>> {
        dbc_message_name(self.slots, self.transfers, event).map(|name| Meaning {
            name: Name::new(name),
            role: Role::Message,
            status: Status::Neutral,
            symbol: None,
        })
    }

    fn detail(&self, event: &Observed<CanFrame>) -> Option<String> {
        dbc_text(
            self.slots,
            self.transfers,
            event,
            self.summary,
            self.choices,
        )
    }
}
