//! Reading a pull request for the right panel's tab: the `pullRequests.*` calls to the server
//! that owns the thread, and their answers and errors as the model has them.

use kiln_client::environment::{EnvironmentClient, MutationError};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use super::ClientBackend;
use crate::model::Update;
use crate::model::pull_request_panel::{
    PullRequestAnswer, PullRequestMethod, PullRequestTarget, ReadFailure,
};

impl ClientBackend {
    /// Makes each read under its own request number, all after the cache is dropped when
    /// `invalidate` asks for that.
    pub(super) fn read_pull_request(
        &self,
        target: PullRequestTarget,
        reads: Vec<(PullRequestMethod, u64)>,
        invalidate: bool,
    ) {
        let shared = self.shared.clone();
        let client = self.shared.registry.get(target.environment_id.as_str());
        self.shared.handle.spawn(async move {
            let ready = match &client {
                None => Err(ReadFailure::NotConnected),
                Some(client) if invalidate => drop_cache(client, &target).await,
                Some(_) => Ok(()),
            };
            for (method, request) in reads {
                let (shared, client, target) = (shared.clone(), client.clone(), target.clone());
                let ready = ready.clone();
                tokio::spawn(async move {
                    let answer = answer(method, client.as_deref(), &target, ready).await;
                    shared.broadcast(Update::PullRequestRead {
                        target,
                        request,
                        answer,
                    });
                });
            }
        });
    }
}

async fn answer(
    method: PullRequestMethod,
    client: Option<&EnvironmentClient>,
    target: &PullRequestTarget,
    ready: Result<(), ReadFailure>,
) -> PullRequestAnswer {
    let mut input = json!(target.reference);
    match method {
        PullRequestMethod::Detail => {
            // A stored answer of any age is what T3's client shows first; this one keeps its own.
            input["allowStale"] = json!(false);
            PullRequestAnswer::Detail(call("pullRequests.detail", input, client, ready).await)
        }
        PullRequestMethod::Checks => {
            PullRequestAnswer::Checks(call("pullRequests.checks", input, client, ready).await)
        }
        PullRequestMethod::Activity => {
            PullRequestAnswer::Activity(call("pullRequests.activity", input, client, ready).await)
        }
    }
}

/// Calls one method, once the way is clear, and decodes what it answers.
async fn call<T: DeserializeOwned>(
    tag: &str,
    input: Value,
    client: Option<&EnvironmentClient>,
    ready: Result<(), ReadFailure>,
) -> Result<T, ReadFailure> {
    ready?;
    let client = client.ok_or(ReadFailure::NotConnected)?;
    let value = client
        .call(tag, input)
        .await
        .map_err(|error| failure(&error))?;
    serde_json::from_value(value)
        .map_err(|_| ReadFailure::Other("The server's answer could not be read.".to_owned()))
}

async fn drop_cache(
    client: &EnvironmentClient,
    target: &PullRequestTarget,
) -> Result<(), ReadFailure> {
    let input = json!({"reference": target.reference});
    match client.call("pullRequests.invalidate", input).await {
        Ok(_) => Ok(()),
        Err(error) => match failure(&error) {
            // The reads themselves say what the server can't do.
            ReadFailure::Unsupported => Ok(()),
            failure => Err(failure),
        },
    }
}

/// Why a read failed, in words for the user. T3's `message` is computed by its client and not
/// sent, so the words come from the error's fields.
fn failure(error: &MutationError) -> ReadFailure {
    let other = |text: &str| ReadFailure::Other(text.to_owned());
    match error {
        MutationError::NotConnected | MutationError::Disconnected(_) => ReadFailure::NotConnected,
        MutationError::Defect(defect)
            if defect
                .as_str()
                .is_some_and(|text| text.starts_with("Unknown request tag")) =>
        {
            ReadFailure::Unsupported
        }
        MutationError::Defect(_) | MutationError::Interrupted | MutationError::Decode(_) => {
            other("The server could not complete the request.")
        }
        MutationError::Rejected { error, .. } => rejected(error),
    }
}

/// `PullRequestUnavailableError`, `PullRequestOperationError`, or what another error says.
fn rejected(error: &Value) -> ReadFailure {
    let text = |key: &str| {
        error[key]
            .as_str()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    let requirement = |fallback: &str| {
        ReadFailure::Setup(text("requirement").unwrap_or_else(|| fallback.to_owned()))
    };
    match (error["_tag"].as_str(), error["reason"].as_str()) {
        (Some("PullRequestUnavailableError"), Some("cli-missing")) => {
            requirement("The tool this host is read through is not installed or set up.")
        }
        (Some("PullRequestUnavailableError"), Some("cli-unauthenticated")) => {
            requirement("This host has no working credentials.")
        }
        (Some("PullRequestUnavailableError"), Some("provider-unsupported")) => {
            ReadFailure::Other("The server can't read pull requests from this host yet.".to_owned())
        }
        (Some("PullRequestUnavailableError"), Some("repository-without-project")) => {
            ReadFailure::Other(match text("host") {
                Some(host) => format!(
                    "No project on the server is on {host}. Add any {host} project to read its pull requests."
                ),
                None => format!(
                    "{} is not a project on the server. Add it as a project to read its pull requests.",
                    text("repository").unwrap_or_else(|| "This repository".to_owned())
                ),
            })
        }
        _ => ReadFailure::Other(
            text("detail")
                .or_else(|| text("message"))
                .unwrap_or_else(|| "The server refused the request.".to_owned()),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(error: Value) -> ReadFailure {
        failure(&MutationError::Rejected {
            message: error.to_string(),
            error,
        })
    }

    #[test]
    fn t3s_errors_are_put_in_words() {
        let unavailable = |fields: Value| {
            let mut error = json!({"_tag": "PullRequestUnavailableError"});
            error
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            refused(error)
        };
        assert_eq!(
            unavailable(json!({"reason": "cli-missing", "requirement": "Install the GitHub CLI."})),
            ReadFailure::Setup("Install the GitHub CLI.".into())
        );
        // Older servers send no requirement: T3's own words stand in.
        assert_eq!(
            unavailable(json!({"reason": "cli-unauthenticated"})),
            ReadFailure::Setup("This host has no working credentials.".into())
        );
        assert_eq!(
            unavailable(json!({"reason": "repository-without-project", "repository": "a/b"})),
            ReadFailure::Other(
                "a/b is not a project on the server. Add it as a project to read its pull requests."
                    .into()
            )
        );
        assert_eq!(
            refused(
                json!({"_tag": "PullRequestOperationError", "operation": "detail",
                           "detail": "GitHub API rate limit exceeded."})
            ),
            ReadFailure::Other("GitHub API rate limit exceeded.".into())
        );
        assert_eq!(
            refused(json!({"_tag": "SomethingNew", "secret": 1})),
            ReadFailure::Other("The server refused the request.".into()),
            "raw JSON is never shown"
        );
    }

    #[test]
    fn only_an_unknown_method_means_the_server_is_too_old() {
        let unknown = kiln_protocol::rpc::unknown_request_tag("pullRequests.detail");
        assert_eq!(
            failure(&MutationError::Defect(unknown)),
            ReadFailure::Unsupported
        );
        assert!(matches!(
            failure(&MutationError::Defect(json!("boom"))),
            ReadFailure::Other(_)
        ));
    }
}
