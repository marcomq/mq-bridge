use thiserror::Error;

/// Render an `anyhow` cause chain like `{:#}` does, but skip a link whose text an
/// earlier one already contains. Some client errors display their own source verbatim
/// (`sqlx::Error::Database` is `"error returned from database: {source}"`), so the plain
/// chain form printed every database error twice, joined by `: `. A classified error
/// wrapped in another one is named by its class alone, and not at all when the class
/// before it is the same.
fn chain(outer: &str, err: &anyhow::Error) -> String {
    let mut out = String::new();
    let mut class = outer;
    for cause in err.chain() {
        let text = match class_of(cause) {
            Some(inner) if inner == class => continue,
            Some(inner) => {
                class = inner;
                inner.to_string()
            }
            None => cause.to_string(),
        };
        if out.is_empty() {
            out = text;
        } else if !out.contains(&text) {
            out.push_str(": ");
            out.push_str(&text);
        }
    }
    out
}

/// The class a classified error with a cause names itself by, as in its `Display`.
fn class_of(cause: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    match cause.downcast_ref::<ProcessingError>() {
        Some(ProcessingError::Retryable(_)) => Some(RETRYABLE),
        Some(ProcessingError::NonRetryable(_)) => Some(NON_RETRYABLE),
        Some(ProcessingError::Connection(_)) => Some(CONNECTION),
        None => match cause.downcast_ref::<ConsumerError>() {
            Some(ConsumerError::Connection(_)) => Some(CONSUMER_CONNECTION),
            Some(ConsumerError::Permanent(_)) => Some(PERMANENT),
            _ => None,
        },
    }
}

const RETRYABLE: &str = "retryable error";
const NON_RETRYABLE: &str = "non-retryable error";
const CONNECTION: &str = "connection error";
const CONSUMER_CONNECTION: &str = "consumer connection error";
const PERMANENT: &str = "permanent consumer error";

/// Errors that can occur during message processing (handling or publishing).
///
/// Every variant formats its whole cause chain. A plain `{}` prints
/// only the outermost `.context(...)`, and these errors are routinely flattened into a
/// string on the way to the route and the logs, which threw away whatever the client
/// library actually said (a driver reason code, an HTTP status detail).
#[derive(Error, Debug)]
pub enum ProcessingError {
    /// A transient error occurred. The operation should be retried.
    #[error("{}: {}", RETRYABLE, chain(RETRYABLE, .0))]
    Retryable(#[source] anyhow::Error),
    /// A permanent error occurred. The operation should not be retried.
    #[error("{}: {}", NON_RETRYABLE, chain(NON_RETRYABLE, .0))]
    NonRetryable(#[source] anyhow::Error),
    /// A connection-level error occurred. Used to signal broker disconnects, etc.
    #[error("{}: {}", CONNECTION, chain(CONNECTION, .0))]
    Connection(#[source] anyhow::Error),
}
impl ProcessingError {
    pub fn is_connection_error(&self) -> bool {
        matches!(self, ProcessingError::Connection(_))
    }
}

pub type HandlerError = ProcessingError;
pub type PublisherError = ProcessingError;

/// Errors that can occur when consuming messages. Causes are formatted like
/// [`ProcessingError`]'s, and for the same reason.
#[derive(Error, Debug)]
pub enum ConsumerError {
    /// A transport-level or other error occurred that should trigger a reconnect.
    #[error("{}: {}", CONSUMER_CONNECTION, chain(CONSUMER_CONNECTION, .0))]
    Connection(#[source] anyhow::Error),

    /// A consumer gap was detected: the requested events were already garbage-collected.
    #[error("consumer gap: requested offset {requested} but earliest available is {base}")]
    Gap { requested: u64, base: u64 },

    /// The consumer has reached the end of the stream and has shut down gracefully.
    #[error("consumer reached end of stream")]
    EndOfStream,

    /// A permanent, non-retryable error: the message cannot be processed and must
    /// not be re-read (e.g. failed AEAD decryption/authentication of a payload).
    #[error("{}: {}", PERMANENT, chain(PERMANENT, .0))]
    Permanent(#[source] anyhow::Error),
}

/// An endpoint configuration that cannot work as given. Return it from
/// `create_consumer` or `create_publisher`, and the route stops instead of
/// reconnecting: `config::resolve(value).map_err(InvalidConfig)?`.
#[derive(Error, Debug)]
#[error(transparent)]
pub struct InvalidConfig(pub anyhow::Error);

/// A failure that says nothing about the connection to the output: the target answered, or the
/// route's own handler failed. A route that serves clients doesn't reconnect for it.
#[derive(Error, Debug)]
#[error(transparent)]
pub(crate) struct StillConnected(anyhow::Error);

impl ProcessingError {
    pub(crate) fn still_connected(self) -> Self {
        let mark = |e: anyhow::Error| match e.is::<StillConnected>() {
            true => e,
            false => StillConnected(e).into(),
        };
        match self {
            Self::Retryable(e) => Self::Retryable(mark(e)),
            Self::Connection(e) => Self::Connection(mark(e)),
            permanent => permanent,
        }
    }

    pub(crate) fn is_still_connected(&self) -> bool {
        match self {
            Self::Retryable(e) | Self::Connection(e) => e.is::<StillConnected>(),
            Self::NonRetryable(_) => false,
        }
    }

    /// `text` as a retryable error that stands for `self`.
    #[cfg_attr(not(feature = "config"), allow(dead_code))]
    pub(crate) fn reworded(&self, text: String) -> Self {
        let error = Self::Retryable(anyhow::Error::msg(text));
        match self.is_still_connected() {
            true => error.still_connected(),
            false => error,
        }
    }
}

/// Why a message that `Handler::handle_many` never handled failed.
#[derive(Error, Debug)]
#[error("batch aborted after earlier retryable handler failure")]
pub(crate) struct BatchAborted;

impl From<anyhow::Error> for ConsumerError {
    fn from(err: anyhow::Error) -> Self {
        // Preserve a classification the source already made — downgrading an existing
        // `Permanent` to `Connection` would make the route retry something that cannot heal.
        if err.is::<InvalidConfig>() {
            return ConsumerError::Permanent(err);
        }
        match err.downcast::<ConsumerError>() {
            Ok(classified) => classified,
            // Otherwise a generic error is connection-level, and therefore retryable.
            Err(err) => ConsumerError::Connection(err),
        }
    }
}

impl From<anyhow::Error> for ProcessingError {
    fn from(err: anyhow::Error) -> Self {
        if err.is::<InvalidConfig>() {
            return ProcessingError::NonRetryable(err);
        }
        // Keep a classification that travelled through `anyhow`; a generic error is retryable.
        if err.chain().next().is_some_and(|e| e.is::<Self>()) {
            return match err.downcast::<Self>() {
                Ok(classified) => classified,
                Err(err) => ProcessingError::Retryable(err),
            };
        }
        // Classified under a `.context(...)`: wrap the whole error so the context stays.
        let wrap: fn(anyhow::Error) -> Self = match err.downcast_ref::<Self>() {
            Some(ProcessingError::NonRetryable(_)) => ProcessingError::NonRetryable,
            Some(ProcessingError::Connection(_)) => ProcessingError::Connection,
            _ => ProcessingError::Retryable,
        };
        wrap(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_connection_error_only_matches_connection_variant() {
        assert!(ProcessingError::Connection(anyhow::anyhow!("offline")).is_connection_error());
        assert!(!ProcessingError::Retryable(anyhow::anyhow!("retry")).is_connection_error());
        assert!(!ProcessingError::NonRetryable(anyhow::anyhow!("stop")).is_connection_error());
    }

    #[test]
    fn test_anyhow_error_conversions_use_default_variants() {
        let consumer_error = ConsumerError::from(anyhow::anyhow!("consumer failure"));
        assert!(matches!(consumer_error, ConsumerError::Connection(_)));

        let processing_error = ProcessingError::from(anyhow::anyhow!("processing failure"));
        assert!(matches!(processing_error, ProcessingError::Retryable(_)));
    }

    #[test]
    fn test_anyhow_conversion_preserves_existing_classification() {
        let permanent = ConsumerError::from(anyhow::Error::new(ConsumerError::Permanent(
            anyhow::anyhow!("decrypt failed"),
        )));
        assert!(matches!(permanent, ConsumerError::Permanent(_)));

        let end = ConsumerError::from(anyhow::Error::new(ConsumerError::EndOfStream));
        assert!(matches!(end, ConsumerError::EndOfStream));
    }

    #[test]
    fn a_processing_classification_survives_a_trip_through_anyhow() {
        let permanent =
            anyhow::Error::new(ProcessingError::NonRetryable(anyhow::anyhow!("bad row")));
        let back = ProcessingError::from(permanent);
        assert!(matches!(back, ProcessingError::NonRetryable(_)));
        assert_eq!(back.to_string(), "non-retryable error: bad row");

        let offline = anyhow::Error::new(ProcessingError::Connection(anyhow::anyhow!("offline")))
            .context("send to orders");
        let back = ProcessingError::from(offline);
        assert!(back.is_connection_error());
        assert!(back.to_string().contains("send to orders"), "{back}");
    }

    #[test]
    fn test_display_keeps_the_whole_cause_chain() {
        // What an endpoint does: a client-library error, then a `.context()` on top. The
        // context alone ("MQ connect failed") is useless without the reason code under it.
        let cause = anyhow::anyhow!("MQRC_NOT_AUTHORIZED (2035)").context("MQ connect failed");
        let rendered = ProcessingError::Retryable(cause).to_string();
        assert!(
            rendered.contains("MQ connect failed") && rendered.contains("MQRC_NOT_AUTHORIZED"),
            "cause chain was flattened away: {rendered}"
        );

        let cause = anyhow::anyhow!("broken pipe").context("read failed");
        let rendered = ConsumerError::Connection(cause).to_string();
        assert!(rendered.contains("broken pipe"), "{rendered}");
    }

    /// `sqlx::Error::Database` displays its own source verbatim, so the plain chain form
    /// rendered every database error twice, joined by `: `.
    #[test]
    fn test_display_does_not_repeat_a_self_describing_cause() {
        #[derive(Debug, Error)]
        #[error("column \"blob\" is of type bytea but expression is of type text at line 586")]
        struct Inner;

        #[derive(Debug, Error)]
        #[error("error returned from database: {0}")]
        struct Outer(#[source] Inner);

        let rendered = ProcessingError::NonRetryable(anyhow::Error::new(Outer(Inner))).to_string();
        assert_eq!(
            rendered,
            "non-retryable error: error returned from database: column \"blob\" is of type bytea \
             but expression is of type text at line 586"
        );
    }

    #[test]
    fn a_wrapped_classification_is_named_once() {
        let inner = ProcessingError::NonRetryable(anyhow::anyhow!("Arrow: bad cast"));
        let twice = ProcessingError::NonRetryable(anyhow::Error::new(inner));
        let thrice = ProcessingError::NonRetryable(anyhow::Error::new(twice));
        assert_eq!(thrice.to_string(), "non-retryable error: Arrow: bad cast");

        let end = ProcessingError::NonRetryable(anyhow::Error::new(ConsumerError::EndOfStream));
        assert_eq!(
            end.to_string(),
            "non-retryable error: consumer reached end of stream"
        );

        let other = ProcessingError::NonRetryable(anyhow::Error::new(ProcessingError::Connection(
            anyhow::anyhow!("reset"),
        )));
        assert_eq!(
            other.to_string(),
            "non-retryable error: connection error: reset"
        );
    }

    #[test]
    fn an_invalid_config_is_permanent_on_either_side_even_under_context() {
        let invalid =
            || anyhow::Error::new(InvalidConfig(anyhow::anyhow!("no url"))).context("route x");
        assert!(matches!(
            ConsumerError::from(invalid()),
            ConsumerError::Permanent(_)
        ));
        assert!(matches!(
            ProcessingError::from(invalid()),
            ProcessingError::NonRetryable(_)
        ));
        assert_eq!(format!("{:#}", invalid()), "route x: no url");
    }

    #[test]
    fn test_consumer_error_display_messages() {
        assert_eq!(
            ConsumerError::Gap {
                requested: 42,
                base: 9
            }
            .to_string(),
            "consumer gap: requested offset 42 but earliest available is 9"
        );
        assert_eq!(
            ConsumerError::EndOfStream.to_string(),
            "consumer reached end of stream"
        );
    }
}
