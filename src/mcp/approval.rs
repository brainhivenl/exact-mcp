//! MCP 2026-07-28 carries the form in a tool result. Only the opaque handle
//! crosses the wire; the approved action stays with this stdio connection.
use super::*;
use rmcp::model::{ElicitRequest, InputRequest, InputRequiredResult};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::time::Instant;

#[derive(Clone, Default)]
pub(super) struct Pending(Arc<Mutex<HashMap<String, (Instant, String)>>>);

pub(crate) struct Round<'a> {
    pub(super) server: &'a FinanceServer,
    pub(super) context: &'a RequestContext<RoleServer>,
    pub(super) state: RequestState,
    pub(super) responses: InputResponses,
}

pub(crate) enum Decision {
    Prompt(InputRequiredResult),
    Answer(Option<bool>),
}

impl Round<'_> {
    pub(crate) fn is_retry(&self) -> bool {
        self.state.0.is_some() || self.responses.0.is_some()
    }
    pub(crate) async fn ask(self, message: String, timeout: Duration) -> Result<Decision> {
        if self.server.require_approval {
            ensure!(
                message.encode_utf16().count() <= 7000,
                "Review too large for the approval channel; no write attempted"
            );
        }
        if self
            .context
            .protocol_version()
            .is_none_or(|v| v < ProtocolVersion::V_2026_07_28)
        {
            ensure!(!self.is_retry(), "Unexpected approval continuation");
            return Ok(Decision::Answer(
                McpAsk {
                    context: self.context,
                    timeout,
                }
                .ask(&message)
                .await?,
            ));
        }
        let supported = self
            .context
            .client_capabilities()
            .and_then(|c| c.elicitation)
            .is_some_and(|e| e.form.is_some() || e.url.is_none());
        if !supported {
            ensure!(!self.is_retry(), "Missing form capability");
            return Ok(Decision::Answer(None));
        }
        self.server
            .pending
            .exchange(message, self.state, self.responses, timeout)
    }
}

impl Pending {
    fn exchange(
        &self,
        message: String,
        RequestState(state): RequestState,
        InputResponses(responses): InputResponses,
        timeout: Duration,
    ) -> Result<Decision> {
        let mut pending = self
            .0
            .lock()
            .map_err(|_| anyhow::anyhow!("Approval store unavailable"))?;
        let now = Instant::now();
        pending.retain(|_, (expiry, _)| *expiry > now);
        if let Some(key) = state {
            let (_, expected) = pending
                .remove(&key)
                .context("Unknown, consumed or expired approval; no write")?;
            ensure!(expected == message, "Action or preview changed; no write");
            let replies = responses.context("Missing approval response")?;
            ensure!(replies.len() == 1, "Expected one approval response");
            let reply = replies.get("approval").context("Missing approval")?;
            let yes = reply["action"] == "accept" && reply["content"]["confirmed"] == true;
            return Ok(Decision::Answer(Some(yes)));
        }
        ensure!(responses.is_none(), "Unsolicited approval response");
        ensure!(pending.len() < 32, "Too many pending approvals");
        let key = crate::oauth::random_state()?;
        let form = InputRequest::Elicitation(ElicitRequest::new(confirmation_form(&message)?));
        pending.insert(key.clone(), (now + timeout, message));
        Ok(Decision::Prompt(InputRequiredResult::new(
            Some([("approval".to_owned(), form)].into()),
            Some(key),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge(pending: &Pending, timeout: Duration) -> String {
        let Decision::Prompt(prompt) = pending
            .exchange(
                "Book A".into(),
                RequestState(None),
                InputResponses(None),
                timeout,
            )
            .unwrap()
        else {
            panic!("expected a challenge")
        };
        prompt.request_state.unwrap()
    }
    fn respond(pending: &Pending, token: &str, action: &str, reply: Value) -> Result<Decision> {
        pending.exchange(
            action.to_owned(),
            RequestState(Some(token.to_owned())),
            InputResponses(Some([("approval".to_owned(), reply)].into())),
            DEFAULT_APPROVAL_TIMEOUT,
        )
    }
    #[tokio::test(start_paused = true)]
    async fn delayed_purchase_reply_uses_the_remaining_preview_window() {
        let pending = Pending::default();
        let yes = json!({"action":"accept","content":{"confirmed":true}});
        let short = challenge(&pending, DEFAULT_APPROVAL_TIMEOUT);
        let purchase = challenge(&pending, Duration::from_secs(60 * 60));
        let expiring = challenge(&pending, Duration::from_secs(19 * 60));
        tokio::time::advance(Duration::from_secs(19 * 60)).await;
        assert!(respond(&pending, &short, "Book A", yes.clone()).is_err());
        assert!(respond(&pending, &expiring, "Book A", yes.clone()).is_err());
        assert!(matches!(
            respond(&pending, &purchase, "Book A", yes.clone()),
            Ok(Decision::Answer(Some(true)))
        ));
        assert!(respond(&pending, &purchase, "Book A", yes).is_err());
    }

    #[test]
    fn only_a_single_explicit_true_can_approve_the_unchanged_review() {
        let pending = Pending::default();
        let yes = json!({"action":"accept","content":{"confirmed":true}});
        let token = challenge(&pending, DEFAULT_APPROVAL_TIMEOUT);
        assert!(respond(&Pending::default(), &token, "Book A", yes.clone()).is_err());
        assert!(respond(&pending, &token, "Book B", yes.clone()).is_err());
        assert!(respond(&pending, &token, "Book A", yes.clone()).is_err());
        let expired = challenge(&pending, DEFAULT_APPROVAL_TIMEOUT);
        pending.0.lock().unwrap().get_mut(&expired).unwrap().0 = Instant::now();
        assert!(respond(&pending, &expired, "Book A", yes.clone()).is_err());
        for (reply, expected) in [
            (json!({"action":"cancel"}), false),
            (
                json!({"action":"decline","content":{"confirmed":true}}),
                false,
            ),
            (
                json!({"action":"accept","content":{"confirmed":"true"}}),
                false,
            ),
            (json!({"action":"accept","content":{}}), false),
            (yes.clone(), true),
        ] {
            let token = challenge(&pending, DEFAULT_APPROVAL_TIMEOUT);
            assert!(
                matches!(respond(&pending,&token,"Book A",reply),Ok(Decision::Answer(Some(answer))) if answer==expected)
            );
            assert!(respond(&pending, &token, "Book A", yes.clone()).is_err());
        }
    }
}
