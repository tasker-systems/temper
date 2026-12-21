"""`credentials_from_env`: the opt-in reader of the headless machine-credential contract.

The one module in this package that reads the environment, and only when a caller calls
it. `temper/__init__.py` re-exports it and nothing else in the package imports it:
`Client` and the credential types read no environment. It lives in its own file so the
SDK environment audit can name it exactly.
"""

from __future__ import annotations

import os
from collections.abc import Mapping
from dataclasses import dataclass
from typing import final

from temper.credentials import Ambient, BearerToken, ClientCredentials, Credentials

_TEMPER_AUTH = "TEMPER_AUTH"
_TEMPER_TOKEN = "TEMPER_TOKEN"
_TEMPER_DEVICE_ID = "TEMPER_DEVICE_ID"
_M2M_CLIENT_ID = "TEMPER_M2M_CLIENT_ID"
_M2M_CLIENT_SECRET = "TEMPER_M2M_CLIENT_SECRET"
_M2M_TOKEN_URL = "TEMPER_M2M_TOKEN_URL"
_M2M_AUDIENCE = "TEMPER_M2M_AUDIENCE"
_M2M_REQUIRED = (_M2M_CLIENT_ID, _M2M_CLIENT_SECRET, _M2M_TOKEN_URL)
_M2M_ALL = (*_M2M_REQUIRED, _M2M_AUDIENCE)
_CONTRACT = (_TEMPER_AUTH, _TEMPER_TOKEN, _TEMPER_DEVICE_ID, *_M2M_ALL)

_AMBIENT_MODE = "ambient"
#: The CLI's `looks_like_a_mode_name` (`crates/temper-client/src/auth.rs`): short and shaped
#: like an identifier is safe to echo; anything else may be a secret in the wrong variable.
_MODE_NAME_MAX_LEN = 32
_MODE_NAME_CHARS = frozenset("abcdefghijklmnopqrstuvwxyz0123456789-_")


@final
@dataclass(frozen=True)
class EnvCredentials:
    """What `credentials_from_env` found: a credential for `Client`, and a device id.

    `device_id` is `TEMPER_DEVICE_ID`, or `None` when it is unset; the helper never mints
    one. Pass it to `temper.configure(device_id=...)` if you want it sent.
    """

    credentials: Credentials | Ambient
    device_id: str | None


def credentials_from_env(env: Mapping[str, str] = os.environ) -> EnvCredentials:
    """Choose a credential from the headless machine-credential contract's variables.

    Opt-in: `Client` and the credential types read no environment, and nothing in this
    package calls this. `env` defaults to the process environment; pass a mapping to read
    another. An empty value is the same as an unset one. The rules, in order:

    1. ``TEMPER_AUTH`` set: only ``ambient`` is accepted, and only with no ``TEMPER_TOKEN``
       and no ``TEMPER_M2M_*`` beside it. Returns `Ambient()`.
    2. Any ``TEMPER_M2M_*`` set: ``TEMPER_M2M_CLIENT_ID``, ``TEMPER_M2M_CLIENT_SECRET`` and
       ``TEMPER_M2M_TOKEN_URL`` are required together, ``TEMPER_M2M_AUDIENCE`` is optional
       (Auth0-fronted deployments need it), and ``TEMPER_TOKEN`` must be unset. Returns
       `ClientCredentials`.
    3. ``TEMPER_TOKEN`` set: returns `BearerToken`.
    4. Nothing set: refused.

    Every refusal is a `ValueError`, and no message carries a token or secret: a variable
    is named, never echoed, except a ``TEMPER_AUTH`` value shaped like a mode name. A
    value that is not valid text (a lone surrogate, which is how `os.environ` carries a
    non-UTF-8 byte) is refused rather than read as unset, as the CLI does.
    """
    values = {name: _read(env, name) for name in _CONTRACT}
    device_id = values[_TEMPER_DEVICE_ID]
    token = values[_TEMPER_TOKEN]
    m2m_set = [name for name in _M2M_ALL if values[name] is not None]

    mode = values[_TEMPER_AUTH]
    if mode is not None:
        if mode != _AMBIENT_MODE:
            raise ValueError(
                f"{_TEMPER_AUTH}={_shown_mode(mode)} is not a credential mode; the one value "
                f"is `{_AMBIENT_MODE}`. Unset it to choose a credential from "
                f"TEMPER_M2M_* or {_TEMPER_TOKEN}"
            )
        if token is not None:
            raise ValueError(_two_claims(f"{_TEMPER_AUTH}={_AMBIENT_MODE}", [_TEMPER_TOKEN]))
        if m2m_set:
            raise ValueError(_two_claims(f"{_TEMPER_AUTH}={_AMBIENT_MODE}", m2m_set))
        return EnvCredentials(credentials=Ambient(), device_id=device_id)

    if m2m_set:
        client_id = values[_M2M_CLIENT_ID]
        client_secret = values[_M2M_CLIENT_SECRET]
        token_url = values[_M2M_TOKEN_URL]
        if client_id is None or client_secret is None or token_url is None:
            missing = [name for name in _M2M_REQUIRED if values[name] is None]
            raise ValueError(
                f"incomplete machine credential: TEMPER_M2M_* is partly set and "
                f"{_join(missing)} {'is' if len(missing) == 1 else 'are'} missing; the "
                f"client id, client secret and token URL are required together"
            )
        if token is not None:
            raise ValueError(_two_claims("TEMPER_M2M_*", [_TEMPER_TOKEN]))
        machine = ClientCredentials(
            token_url=token_url,
            client_id=client_id,
            client_secret=client_secret,
            audience=values[_M2M_AUDIENCE],
        )
        return EnvCredentials(credentials=machine, device_id=device_id)

    if token is not None:
        return EnvCredentials(credentials=BearerToken(token), device_id=device_id)

    raise ValueError(
        f"no Temper credential in the environment: set {_TEMPER_TOKEN}, the "
        f"TEMPER_M2M_* machine credential, or {_TEMPER_AUTH}={_AMBIENT_MODE}"
    )


def _read(env: Mapping[str, str], name: str) -> str | None:
    """One variable: `None` when unset or empty, refused when it is not valid text."""
    value = env.get(name)
    if not value:
        return None
    # `os.environ` decodes with surrogateescape, so a byte that is not UTF-8 arrives as a
    # lone surrogate. Read as unset, it would fall through to another custody, the one
    # outcome a misconfiguration must not reach.
    if any("\ud800" <= ch <= "\udfff" for ch in value):
        raise ValueError(f"{name} is set but is not valid UTF-8 text; fix or unset it")
    return value


def _shown_mode(value: str) -> str:
    if len(value) <= _MODE_NAME_MAX_LEN and all(ch in _MODE_NAME_CHARS for ch in value):
        return f'"{value}"'
    return "<withheld: not a mode name>"


def _two_claims(first: str, others: list[str]) -> str:
    return (
        f"{first} and {_join(others)} are both set: two custody claims for one process; unset one"
    )


def _join(names: list[str]) -> str:
    return names[0] if len(names) == 1 else f"{', '.join(names[:-1])} and {names[-1]}"
