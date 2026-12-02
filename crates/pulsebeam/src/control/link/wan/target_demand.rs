use pulsebeam_fabric::media::target_demand::SummaryTx;
use pulsebeam_runtime::sync::oneshot;

#[derive(Default)]
pub(super) struct ProjectionTx {
    selected: bool,
    selecting: Option<oneshot::Receiver<bool>>,
    pub(super) summary: SummaryTx,
}

impl ProjectionTx {
    pub(super) fn is_selected(&self) -> bool {
        self.selected
    }

    pub(super) fn select(
        &mut self,
        request: impl FnOnce() -> Option<oneshot::Receiver<bool>>,
    ) -> bool {
        if !self.selected {
            if let Some(receipt) = &mut self.selecting {
                match receipt.try_recv() {
                    Ok(selected) => self.selected = selected,
                    Err(oneshot::error::TryRecvError::Empty) => return false,
                    Err(oneshot::error::TryRecvError::Closed) => {}
                }
                self.selecting = None;
            } else {
                self.selecting = request();
            }
        }
        self.selected
    }
}
