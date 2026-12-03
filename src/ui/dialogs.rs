use super::*;

impl App {
    /// Password box answering a waiting job. OK = typed value, Cancel = None. If the window vanishes without an answer the sender is dropped and the job counts as cancelled.
    pub(super) fn open_password_prompt(&mut self, request: PasswordRequest) {
        let title = self.language_pack.text("RES.TITLE_PASSWORD", "Password");
        let message = self
            .language_pack
            .text("RES.MSG_PASSWORD", "Enter a password.");
        let reply = request.reply;
        self.prompt(&title, &message, "", None, true, move |_, value, _| {
            let _ = reply.send(value);
        });
    }

    pub(super) fn dialogs(&mut self, ctx: &egui::Context) {
        // Original FUN_004399b4 = C# RequestArchivePasswordAsync: TfGetText(TITLE_PASSWORD, MSG_PASSWORD, empty text, masked).
        if let Some(request) = self.password_request.take() {
            self.open_password_prompt(request);
        }
        self.file_progress_ui(ctx);
        self.concurrent_transfers_ui(ctx);
        self.delete_preparation_ui(ctx);
        self.archive_clipboard_notice_ui(ctx);
        // Result text window (error lists, comparison results, archive properties). Read-only.
        if let Some(document) = &mut self.text {
            let mut close = false;
            let close_label = self
                .language_pack
                .text("formCleanup.Caption.btnClose", "Close");
            let window_id = egui::Id::new("ndr-result-document");
            super::keep_opaque(ctx, window_id);
            let title = document.title.clone();
            egui::Window::new(&title)
                .id(window_id)
                .title_bar(false)
                .collapsible(false)
                .frame(egui::Frame::popup(&ctx.style()))
                .default_width(900.0)
                .default_height(580.0)
                .show(ctx, |ui| {
                    if super::popup_title_row(ui, &title, Some(ui.available_width()), true).0 {
                        close = true;
                    }
                    egui::ScrollArea::both().show(ui, |ui| {
                        let edit = egui::TextEdit::multiline(&mut document.text)
                            .font(egui::TextStyle::Monospace)
                            .desired_width(f32::INFINITY)
                            .desired_rows(26)
                            .interactive(false);
                        ui.add(edit);
                    });
                    if ui.button(&close_label).clicked() {
                        close = true;
                    }
                });
            if close {
                self.text = None;
            }
        }
    }
}
