"""The SDK's error tree, and the mapper that produces it.

The generated core raises exactly two shapes: `ApiException` (an HTTP status the
server answered with) and, for a transport failure, whatever `urllib3` raised —
the generated `rest.py` translates only `SSLError`, so a refused connection or a
read timeout escapes as a raw `urllib3.exceptions.HTTPError`. Neither shape says
whether retrying would help. This module answers that.

The split is load-bearing rather than decorative, and it is the same split the gem
draws (`clients/temper-rb/lib/temper/errors.rb`): a 409 classified transient spins
a worker forever, and a 503 classified permanent is silently dropped.

ONE DELIBERATE DIVERGENCE FROM THE GEM'S NAMES. The gem calls the transport failure
`Temper::ConnectionError`; here it is `TransportError`, because `ConnectionError`
is a Python builtin (an `OSError` subclass). A `temper.ConnectionError` would shadow
it inside every module that did `from temper import *` or `from temper.errors import
ConnectionError`, and an `except ConnectionError` written against either meaning
would silently catch the other. The tree is a port, not a transliteration.
"""

from __future__ import annotations

import json
import math
from datetime import UTC, datetime
from email.utils import parsedate_to_datetime
from typing import Any

import urllib3.exceptions

from temper.generated.exceptions import ApiException
from temper.generated.models.failed_expectation import FailedExpectation
from temper.generated.models.precondition_failure import PreconditionFailure
from temper.generated.models.refusal import Refusal


class TemperError(Exception):
    """Base of the tree. Carries the server's envelope, not just a message."""

    def __init__(
        self,
        message: str | None = None,
        *,
        status: int | None = None,
        code: str | None = None,
        details: Any = None,
    ) -> None:
        super().__init__(message)
        self.status = status
        self.code = code
        self.details = details


class TransientError(TemperError):
    """Let these escape a job: a retry is what fixes them."""


class RateLimited(TransientError):
    """A 429: a rate limit refused the request. `Client.call` never re-sends one, read or write.

    `retry_after` is the wait the answer's `Retry-After` named, in whole seconds: delay-seconds as
    sent, or an HTTP-date counted down from now (a part-second rounds up, a date already past is
    `0`). `None` means the answer named no wait: no header, or one that is neither form. Send the
    request again no sooner than `retry_after` seconds from now. `code` is `"TOO_MANY_REQUESTS"`
    when the refusal is temper's own per-principal budget; a 429 from in front of the API (an edge
    limit, a proxy) may carry no envelope and no `Retry-After`, so `code` and `retry_after` are
    `None`.

    Transient: the same request can succeed once the wait has passed, so a job that lets it escape
    is retried by its own queue.
    """

    def __init__(
        self,
        message: str | None = None,
        *,
        retry_after: int | None = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(message, **kwargs)
        self.retry_after = retry_after


class ServerError(TransientError):
    pass


class TransportError(TransientError):
    """The request never got an HTTP answer: DNS, connect, TLS, read timeout."""


class PermanentError(TemperError):
    """Catch these: retrying will not help. Dead-letter them."""


class Unauthorized(PermanentError):
    pass


class Forbidden(PermanentError):
    pass


class SystemAccessRequired(Forbidden):
    """The one error whose `details` is a typed payload rather than a free-form blob.

    The server says *why* it refused, so a worker can tell "never granted" from
    "granted and then revoked" without matching on the message string.
    """

    @property
    def refusal(self) -> Refusal | None:
        """The refusal as a generated model — `Denied`, `Revoked`, `IllegalTransition`, …

        `None` means this build cannot name the refusal: either the server sent none
        (it predates the typed 403) or it sent a kind added after this package was
        generated. Reach for `refusal_kind` in that case — a name we cannot resolve is
        still worth logging.

        The gem has to `transform_keys(&:to_sym)` here, because its ApiClient
        deserializes with `symbolize_names` while the error envelope arrives
        string-keyed, and feeding string keys to the oneOf dispatcher resolves to nil
        SILENTLY. Python has no such split: `Refusal.from_dict` reads the same string
        keys the envelope carries. It raises `ValueError` on no match rather than
        returning None, so the unresolvable case is caught rather than conflated with
        "the server sent nothing".
        """
        raw = self._refusal_dict()
        if raw is None:
            return None
        try:
            return Refusal.from_dict(raw)
        except ValueError:
            return None

    @property
    def refusal_kind(self) -> str | None:
        """The refusal's discriminator as the server sent it, resolvable or not."""
        raw = self._refusal_dict()
        if raw is None:
            return None
        kind = raw.get("kind")
        return kind if isinstance(kind, str) else None

    def _refusal_dict(self) -> dict[str, Any] | None:
        if not isinstance(self.details, dict):
            return None
        raw = self.details.get("refusal")
        return raw if isinstance(raw, dict) else None


class NotFound(PermanentError):
    pass


class Conflict(PermanentError):
    pass


class BadRequest(PermanentError):
    pass


class PreconditionFailed(PermanentError):
    """A guarded write (`expect`, `expect.body` or `If-Match`) found the resource other than it
    expected, so nothing was written.

    Permanent because the same request is refused again: the caller re-reads and decides. A claim
    whose `current` equals the value it wrote is the caller's own earlier attempt having landed,
    not a loss — compare before treating it as one.
    """

    def __init__(
        self,
        message: str | None = None,
        *,
        precondition: Any = None,
        **kwargs: Any,
    ) -> None:
        super().__init__(message, **kwargs)
        self._precondition = precondition if isinstance(precondition, dict) else None

    @property
    def precondition(self) -> PreconditionFailure | None:
        """The refusal's `error.precondition` as a generated model.

        `None` when the server sent none, or sent one this build cannot read (a tier added after
        it was generated).
        """
        if self._precondition is None:
            return None
        try:
            return PreconditionFailure.from_dict(self._precondition)
        except ValueError:
            return None

    @property
    def failed(self) -> list[FailedExpectation]:
        """Every expectation that did not hold, each with `tier`, `key` (absent on a body entry),
        `expected` and `current` (`None`: absent now). Empty when there is no readable payload."""
        failure = self.precondition
        return list(failure.failed) if failure is not None else []


SYSTEM_ACCESS_REQUIRED = "SYSTEM_ACCESS_REQUIRED"

# 422 is mostly axum's serde rejection, a plain-text body. /api/query and /api/data-artifacts/ask
# answer UNREADABLE_PLAN in the envelope, and the two finalize doors a content-hash mismatch.
# 403, 412 and 429 are absent on purpose: each needs more than the status to classify.
_STATUS_CLASSES: dict[int, type[TemperError]] = {
    400: BadRequest,
    401: Unauthorized,
    404: NotFound,
    409: Conflict,
    422: BadRequest,
}


def _parse_envelope(body: Any) -> tuple[str | None, str | None, Any, Any]:
    """The server speaks exactly one envelope: ``{"error":{code,message,details}}``, plus
    ``precondition`` on a 412.

    Anything else — an HTML 502 from a proxy, an undeclared 500 — degrades to a raw
    body on `details` rather than raising inside the error path.

    Most 422 bodies are plain text, a few carry the envelope, and 500/503 are
    declared on no operation, so every body is parsed opportunistically and
    classified off the raw HTTP status.
    """
    if body is None or body == "":
        return None, None, None, None
    try:
        parsed = json.loads(body)
    except (ValueError, TypeError):
        return None, None, body, None
    if not isinstance(parsed, dict):
        return None, None, body, None
    error = parsed.get("error")
    if not isinstance(error, dict):
        return None, None, body, None
    return error.get("code"), error.get("message"), error.get("details"), error.get("precondition")


def _retry_after(exc: ApiException) -> int | None:
    headers = getattr(exc, "headers", None) or {}
    raw = headers.get("Retry-After") or headers.get("retry-after")
    if raw is None:
        return None
    return _retry_after_seconds(str(raw), datetime.now(UTC))


def _retry_after_seconds(raw: str, now: datetime) -> int | None:
    """The wait one `Retry-After` value names, in whole seconds, or `None` when it names none.

    RFC 9110 allows delay-seconds (what temper's server sends) or an HTTP-date, which an
    intermediary may send and which counts down from `now`. A part-second rounds up, so the wait is
    never shorter than the one named, and a date already past is `0`. Anything else (a negative or
    fractional number, prose) names no wait: guessing a duration from it would not be honest.
    """
    value = raw.strip()
    if value.isascii() and value.isdigit():
        return int(value)
    try:
        at = parsedate_to_datetime(value)
    except (TypeError, ValueError, IndexError):
        return None
    if at.tzinfo is None:
        # `-0000` parses to a naive datetime; an HTTP-date is always GMT.
        at = at.replace(tzinfo=UTC)
    return max(math.ceil((at - now).total_seconds()), 0)


def map_error(exc: BaseException) -> TemperError:
    """Translate one generated-core failure into the tree above.

    Accepts both shapes the core can raise. A `urllib3` error never reached an HTTP
    status at all, so it classifies as `TransportError` — transient — without
    consulting a body it does not have.
    """
    if isinstance(exc, urllib3.exceptions.HTTPError):
        return TransportError(str(exc) or type(exc).__name__)

    if not isinstance(exc, ApiException):
        raise TypeError(f"map_error expects ApiException or urllib3 HTTPError, got {type(exc)!r}")

    status = exc.status
    code, message, details, precondition = _parse_envelope(exc.body)
    # ApiException.__str__ decorates itself with status/headers/body when it has
    # them, so it is only a useful fallback once the envelope yielded nothing.
    if message is None:
        message = str(exc)

    # status 0 is what the generated rest.py assigns to an SSL failure and to a
    # request it could not even build: no HTTP answer, so transport.
    if status is None or status == 0:
        return TransportError(message, status=status, code=code, details=details)

    if status == 403:
        cls = SystemAccessRequired if code == SYSTEM_ACCESS_REQUIRED else Forbidden
        return cls(message, status=status, code=code, details=details)

    if status == 412:
        return PreconditionFailed(
            message, precondition=precondition, status=status, code=code, details=details
        )

    if status == 429:
        return RateLimited(
            message,
            retry_after=_retry_after(exc),
            status=status,
            code=code,
            details=details,
        )

    if status in _STATUS_CLASSES:
        return _STATUS_CLASSES[status](message, status=status, code=code, details=details)

    if 500 <= status <= 599:
        return ServerError(message, status=status, code=code, details=details)

    return TemperError(message, status=status, code=code, details=details)
