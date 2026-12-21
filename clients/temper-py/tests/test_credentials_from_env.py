"""`credentials_from_env`: the opt-in reader of the headless machine-credential contract.

Every test but the last hands the helper an explicit mapping. The process environment is
never read or written here, except by the one witness that `Client` itself still reads
none of these variables.
"""

from __future__ import annotations

import dataclasses

import pytest

import temper
from temper import (
    Ambient,
    BearerToken,
    Client,
    ClientCredentials,
    EnvCredentials,
    credentials_from_env,
)
from temper.generated.api.profile_api import ProfileApi
from tests.fixtures import profile_with_entitlements

#: Fake, and shaped like a secret on purpose: the refusal tests assert it never surfaces.
SECRET = "s3cr3t-Value-That-Must-Never-Print"

M2M = {
    "TEMPER_M2M_CLIENT_ID": "cid",
    "TEMPER_M2M_CLIENT_SECRET": SECRET,
}


def m2m(server, **extra: str) -> dict[str, str]:
    return {**M2M, "TEMPER_M2M_TOKEN_URL": f"{server.url}/oauth/token", **extra}


def mint_form(server, creds: ClientCredentials):
    server.respond_json({"access_token": "minted", "expires_in": 3600})
    assert creds.token() == "minted"
    return server.requests[-1].form()


def refusal(env: dict[str, str]) -> ValueError:
    with pytest.raises(ValueError) as excinfo:
        credentials_from_env(env)
    return excinfo.value


def assert_withheld(err: Exception, *values: str) -> None:
    for value in values:
        assert value not in str(err)
        assert value not in repr(err)


# -- the result ---------------------------------------------------------------


def test_the_result_is_frozen():
    result = credentials_from_env({"TEMPER_TOKEN": "tok"})
    assert isinstance(result, EnvCredentials)
    with pytest.raises(dataclasses.FrozenInstanceError):
        result.device_id = "other"  # type: ignore[misc]


# -- rule 1: TEMPER_AUTH --------------------------------------------------------


def test_ambient_returns_ambient_and_the_device_id():
    result = credentials_from_env({"TEMPER_AUTH": "ambient", "TEMPER_DEVICE_ID": "dev-1"})
    assert isinstance(result.credentials, Ambient)
    assert result.device_id == "dev-1"


def test_ambient_with_a_token_is_refused():
    err = refusal({"TEMPER_AUTH": "ambient", "TEMPER_TOKEN": SECRET})
    assert "TEMPER_TOKEN" in str(err)
    assert_withheld(err, SECRET)


@pytest.mark.parametrize(
    "name",
    [
        "TEMPER_M2M_CLIENT_ID",
        "TEMPER_M2M_CLIENT_SECRET",
        "TEMPER_M2M_TOKEN_URL",
        "TEMPER_M2M_AUDIENCE",
    ],
)
def test_ambient_with_any_one_m2m_variable_is_refused(name):
    err = refusal({"TEMPER_AUTH": "ambient", name: SECRET})
    assert name in str(err)
    assert_withheld(err, SECRET)


def test_an_unknown_mode_shaped_like_a_mode_name_is_echoed():
    err = refusal({"TEMPER_AUTH": "proxy-mode_2"})
    assert '"proxy-mode_2"' in str(err)
    assert "ambient" in str(err)


def test_an_unknown_mode_shaped_like_a_secret_is_withheld():
    err = refusal({"TEMPER_AUTH": SECRET})
    assert "withheld" in str(err)
    assert_withheld(err, SECRET)


def test_a_mode_name_over_32_characters_is_withheld():
    long_name = "a" * 33
    err = refusal({"TEMPER_AUTH": long_name})
    assert_withheld(err, long_name)


def test_a_mode_name_of_exactly_32_characters_is_echoed():
    # The CLI's `looks_like_a_mode_name` admits 32; the helper must agree at the edge.
    name = "a" * 32
    err = refusal({"TEMPER_AUTH": name})
    assert f'"{name}"' in str(err)


@pytest.mark.parametrize("short", ["Sk_Live1", "tok.en", "Ambient"])
def test_a_short_value_outside_the_mode_alphabet_is_withheld(short):
    # Short enough to pass the length half, so only the character half withholds it.
    assert len(short) <= 32
    err = refusal({"TEMPER_AUTH": short})
    assert "withheld" in str(err)
    assert_withheld(err, short)


# -- rule 2: the machine set ----------------------------------------------------


def test_full_m2m_without_an_audience_mints_with_none(server):
    result = credentials_from_env(m2m(server))
    assert isinstance(result.credentials, ClientCredentials)
    assert result.device_id is None
    assert mint_form(server, result.credentials) == {
        "grant_type": "client_credentials",
        "client_id": "cid",
        "client_secret": SECRET,
    }


def test_full_m2m_with_an_audience_mints_with_it(server):
    result = credentials_from_env(m2m(server, TEMPER_M2M_AUDIENCE="https://api.test"))
    assert isinstance(result.credentials, ClientCredentials)
    assert mint_form(server, result.credentials)["audience"] == "https://api.test"


def test_an_empty_audience_is_no_audience(server):
    result = credentials_from_env(m2m(server, TEMPER_M2M_AUDIENCE=""))
    assert isinstance(result.credentials, ClientCredentials)
    assert "audience" not in mint_form(server, result.credentials)


def test_m2m_carries_the_device_id(server):
    result = credentials_from_env(m2m(server, TEMPER_DEVICE_ID="dev-1"))
    assert result.device_id == "dev-1"


@pytest.mark.parametrize(
    "missing",
    ["TEMPER_M2M_CLIENT_ID", "TEMPER_M2M_CLIENT_SECRET", "TEMPER_M2M_TOKEN_URL"],
)
def test_partial_m2m_names_the_missing_variable_and_never_the_secret(missing):
    env = {**M2M, "TEMPER_M2M_TOKEN_URL": "https://auth.test/oauth/token"}
    del env[missing]
    err = refusal(env)
    assert "incomplete machine credential" in str(err)
    assert missing in str(err)
    for present in set(env) - {missing}:
        assert present not in str(err)
    assert_withheld(err, SECRET)


def test_an_audience_alone_names_every_missing_variable():
    err = refusal({"TEMPER_M2M_AUDIENCE": "https://api.test"})
    assert "incomplete machine credential" in str(err)
    for name in ("TEMPER_M2M_CLIENT_ID", "TEMPER_M2M_CLIENT_SECRET", "TEMPER_M2M_TOKEN_URL"):
        assert name in str(err)


def test_m2m_with_a_token_is_refused():
    env = {**M2M, "TEMPER_M2M_TOKEN_URL": "https://auth.test/oauth/token", "TEMPER_TOKEN": "t0k"}
    err = refusal(env)
    assert "TEMPER_TOKEN" in str(err)
    assert_withheld(err, SECRET, "t0k")


def assert_chains_nothing(err: BaseException) -> None:
    # A chained exception is printed by every traceback; the constructor's own message
    # names a Python parameter the caller never wrote.
    assert err.__cause__ is None
    assert err.__context__ is None or err.__suppress_context__


@pytest.mark.parametrize(
    ("override", "variable", "value"),
    [
        (
            {"TEMPER_M2M_TOKEN_URL": "http://auth.internal/oauth/token"},
            "TEMPER_M2M_TOKEN_URL",
            "auth.internal",
        ),
        (
            {"TEMPER_M2M_TOKEN_URL": f"https://cid:{SECRET}@auth.test/oauth/token"},
            "TEMPER_M2M_TOKEN_URL",
            SECRET,
        ),
        ({"TEMPER_M2M_CLIENT_ID": "c id"}, "TEMPER_M2M_CLIENT_ID", "c id"),
        ({"TEMPER_M2M_CLIENT_SECRET": f"{SECRET}\n"}, "TEMPER_M2M_CLIENT_SECRET", SECRET),
        (
            {"TEMPER_M2M_CLIENT_SECRET": "tmpr_Swapped9"},
            "TEMPER_M2M_CLIENT_SECRET",
            "tmpr_Swapped9",
        ),
        ({"TEMPER_M2M_AUDIENCE": " https://api.test"}, "TEMPER_M2M_AUDIENCE", "api.test"),
    ],
)
def test_a_refused_m2m_value_names_its_variable_and_never_its_value(override, variable, value):
    env = {**M2M, "TEMPER_M2M_TOKEN_URL": "https://auth.test/oauth/token", **override}
    err = refusal(env)
    assert variable in str(err)
    assert_withheld(err, value)
    assert_chains_nothing(err)
    # Nothing the helper cannot do: it takes no keyword, so it must not offer one, and it
    # must not name the constructor's parameter in place of the variable.
    for parameter in (
        "allow_insecure_http",
        "token_url",
        "client_id ",
        "client_secret ",
        "audience ",
    ):
        assert parameter not in str(err)


def test_a_token_url_carrying_userinfo_echoes_neither_half():
    url = f"https://userinfo-id:{SECRET}@auth.test/oauth/token"
    err = refusal({**M2M, "TEMPER_M2M_TOKEN_URL": url})
    # The same sentence temper-ts and temper-rb give: it points at the helper's own
    # variables, not at a constructor the caller of this helper never wrote.
    assert str(err) == (
        "TEMPER_M2M_TOKEN_URL must not carry userinfo (user:password@); the client id and "
        "secret belong in TEMPER_M2M_CLIENT_ID and TEMPER_M2M_CLIENT_SECRET"
    )
    assert_withheld(err, "userinfo-id", SECRET, url)
    assert_chains_nothing(err)


def test_a_token_url_with_a_trailing_newline_is_told_about_the_whitespace():
    # `TEMPER_M2M_TOKEN_URL="$(cat token_url.txt)"` keeps the newline; the refusal must
    # say so rather than describe a URL shape the value already has.
    err = refusal({**M2M, "TEMPER_M2M_TOKEN_URL": "https://auth.test/oauth/token\n"})
    assert "TEMPER_M2M_TOKEN_URL" in str(err)
    assert "whitespace or control characters" in str(err)
    assert_withheld(err, "auth.test")
    assert_chains_nothing(err)


def test_plain_http_to_a_loopback_token_url_is_accepted():
    result = credentials_from_env({**M2M, "TEMPER_M2M_TOKEN_URL": "http://127.0.0.1:9/token"})
    assert isinstance(result.credentials, ClientCredentials)


def test_a_refused_token_names_its_variable_and_never_its_value():
    err = refusal({"TEMPER_TOKEN": "t0k with space"})
    assert "TEMPER_TOKEN" in str(err)
    assert_withheld(err, "t0k with space")
    assert_chains_nothing(err)


# -- rule 3: TEMPER_TOKEN -------------------------------------------------------


def test_a_token_alone_is_a_bearer_token():
    result = credentials_from_env({"TEMPER_TOKEN": "tok", "TEMPER_DEVICE_ID": "dev-1"})
    assert isinstance(result.credentials, BearerToken)
    assert result.credentials.token() == "tok"
    assert result.device_id == "dev-1"


def test_an_empty_device_id_is_none():
    result = credentials_from_env({"TEMPER_TOKEN": "tok", "TEMPER_DEVICE_ID": ""})
    assert result.device_id is None


# -- rule 4: nothing ------------------------------------------------------------


def test_nothing_set_is_refused():
    err = refusal({})
    assert "no Temper credential in the environment" in str(err)


def test_every_variable_empty_is_the_same_as_nothing_set():
    env = dict.fromkeys(
        (
            "TEMPER_AUTH",
            "TEMPER_TOKEN",
            "TEMPER_DEVICE_ID",
            "TEMPER_M2M_CLIENT_ID",
            "TEMPER_M2M_CLIENT_SECRET",
            "TEMPER_M2M_TOKEN_URL",
            "TEMPER_M2M_AUDIENCE",
        ),
        "",
    )
    err = refusal(env)
    assert "no Temper credential in the environment" in str(err)


# -- values that are not text ---------------------------------------------------


def test_a_surrogate_escaped_value_is_refused_not_unset():
    # What `os.environ` holds for a value that was not valid UTF-8 on a POSIX host:
    # the bad byte survives as a lone surrogate. Read as unset, this would fall
    # through to "nothing set", the one outcome a misconfiguration must not reach.
    raw = b"tok\xff".decode("utf-8", "surrogateescape")
    err = refusal({"TEMPER_TOKEN": raw})
    assert "TEMPER_TOKEN" in str(err)
    assert "not valid" in str(err)
    assert_withheld(err, raw)


# -- the default mapping is the live process environment --------------------------

CONTRACT_VARIABLES = (
    "TEMPER_AUTH",
    "TEMPER_TOKEN",
    "TEMPER_DEVICE_ID",
    "TEMPER_M2M_CLIENT_ID",
    "TEMPER_M2M_CLIENT_SECRET",
    "TEMPER_M2M_TOKEN_URL",
    "TEMPER_M2M_AUDIENCE",
)


def test_with_no_argument_it_reads_the_process_environment_at_call_time(monkeypatch):
    # Set after import, so a default snapshotted at import time (or an empty one) fails.
    for name in CONTRACT_VARIABLES:
        monkeypatch.delenv(name, raising=False)
    monkeypatch.setenv("TEMPER_TOKEN", "from-the-process")
    monkeypatch.setenv("TEMPER_DEVICE_ID", "dev-proc")

    result = credentials_from_env()

    assert isinstance(result.credentials, BearerToken)
    assert result.credentials.token() == "from-the-process"
    assert result.device_id == "dev-proc"


# -- Client reads no environment of its own --------------------------------------


def test_client_ignores_the_contract_variables_in_the_process_environment(server, monkeypatch):
    # One of the two tests that touch the real process environment: it sets every variable
    # of the contract, and an explicit credential with no device id must still win.
    monkeypatch.setenv("TEMPER_AUTH", "ambient")
    monkeypatch.setenv("TEMPER_M2M_CLIENT_ID", "cid")
    monkeypatch.setenv("TEMPER_M2M_CLIENT_SECRET", SECRET)
    monkeypatch.setenv("TEMPER_M2M_TOKEN_URL", f"{server.url}/oauth/token")
    monkeypatch.setenv("TEMPER_TOKEN", "from-the-environment")
    monkeypatch.setenv("TEMPER_DEVICE_ID", "dev-from-the-environment")
    temper.configure(base_url=server.url)
    server.respond_json(profile_with_entitlements())

    Client(BearerToken("explicit")).call(lambda api: ProfileApi(api).get_profile(), idempotent=True)

    assert len(server.requests) == 1
    assert server.requests[-1].headers["authorization"] == "Bearer explicit"
    assert "x-temper-device-id" not in server.requests[-1].headers
