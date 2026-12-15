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

import calendar
import json
import math
import re
import time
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
    sent, or an HTTP-date (IMF-fixdate, RFC 850 or asctime) counted down from now (a part-second
    rounds up, a date already past is `0`). `None` means the answer named no wait: no header, one
    that is neither form, or delay-seconds over 2**53 - 1. Send the request again no sooner than
    `retry_after` seconds from now. The value is the server's, or an intermediary's: a caller that
    sleeps on it should hold it to a ceiling of its own. `code` is `"TOO_MANY_REQUESTS"`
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
    return _retry_after_seconds(str(raw), time.time())


# The largest wait read, in seconds: 2**53 - 1, the largest integer temper-ts can hold exactly. The
# three SDKs share the bound, and a larger value names no wait in each.
MAX_RETRY_AFTER_SECONDS = 2**53 - 1

_DELAY_SECONDS = re.compile(r"[0-9]+")
_MONTH = r"(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)"
_CLOCK = r"([0-9]{2}):([0-9]{2}):([0-9]{2})"
_IMF_FIXDATE = re.compile(
    rf"(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun), ([0-9]{{2}}) {_MONTH} ([0-9]{{4}}) {_CLOCK} GMT"
)
_RFC850_DATE = re.compile(
    rf"(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday), ([0-9]{{2}})-{_MONTH}-([0-9]{{2}}) {_CLOCK} GMT"
)
_ASCTIME_DATE = re.compile(
    rf"(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun) {_MONTH} ( [0-9]|[0-9]{{2}}) {_CLOCK} ([0-9]{{4}})"
)
_MONTHS = ("Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec")


def _retry_after_seconds(raw: str, now: float) -> int | None:
    """The wait one `Retry-After` value names, in whole seconds, or `None` when it names none.

    RFC 9110 allows delay-seconds (what temper's server sends) or an HTTP-date in any of its three
    forms, which an intermediary may send and which counts down from `now` (epoch seconds). A
    part-second rounds up, so the wait is never shorter than the one named, and a date already past
    is `0`. Anything else names no wait: a negative or fractional number, prose, a date that is not
    an HTTP-date (a numeric offset, another zone) or not a calendar date, and delay-seconds over
    `MAX_RETRY_AFTER_SECONDS`. Guessing a duration from such a value would not be honest.
    """
    # RFC 9110's optional whitespace is spaces and tabs; str.strip() would also take Unicode
    # whitespace, which the other SDKs do not. strip(" \t") scans from each end, so a long run of
    # blanks costs linear time; a regex anchored at the end could backtrack quadratically.
    value = raw.strip(" \t")
    if _DELAY_SECONDS.fullmatch(value):
        # int() refuses more than 4300 digits, leading zeros counted, so it converts the digits
        # without them, and only once they are known to be short.
        digits = value.lstrip("0") or "0"
        if len(digits) > len(str(MAX_RETRY_AFTER_SECONDS)):
            return None
        seconds = int(digits)
        return seconds if seconds <= MAX_RETRY_AFTER_SECONDS else None
    at = _http_date(value)
    if at is None:
        return None
    return max(math.ceil(at - now), 0)


def _http_date(value: str) -> int | None:
    """An HTTP-date as epoch seconds: IMF-fixdate, RFC 850 or asctime, and a real calendar date."""
    if match := _IMF_FIXDATE.fullmatch(value):
        day, month, year, hour, minute, second = match.groups()
        full_year = int(year)
    elif match := _RFC850_DATE.fullmatch(value):
        day, month, year, hour, minute, second = match.groups()
        # A two-digit year below 50 is 20xx, and 19xx otherwise, as Ruby's Time.httpdate reads it.
        full_year = int(year) + (2000 if int(year) < 50 else 1900)
    elif match := _ASCTIME_DATE.fullmatch(value):
        month, day, hour, minute, second, year = match.groups()
        full_year = int(year)
    else:
        return None
    month_number = _MONTHS.index(month) + 1
    fields = (full_year, month_number, int(day), int(hour), int(minute), int(second))
    if full_year < 1 or not 1 <= fields[2] <= calendar.monthrange(full_year, month_number)[1]:
        return None
    # A second of 60 is a leap second, which timegm counts as the next minute's first.
    if fields[3] > 23 or fields[4] > 59 or fields[5] > 60:
        return None
    return calendar.timegm(fields)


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
