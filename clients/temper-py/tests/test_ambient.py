"""An ambient credential: held outside the process and attached in transit.

The behaviour pinned here is the CLI's `TEMPER_AUTH=ambient` mode, reached by the caller
passing `Ambient()` where a credential would go: no Authorization header ever leaves
the process, a 401 is the server's answer and is surfaced untouched, and there is no
token anywhere to load, refresh or store.
"""

from __future__ import annotations

import pytest

import temper
from temper import Ambient, BearerToken, Client, Credentials, Unauthorized
from temper.generated.api.profile_api import ProfileApi
from tests.fixtures import profile_with_entitlements

PROFILE = profile_with_entitlements()


@pytest.fixture
def configured(server):
    temper.configure(base_url=server.url)
    return server


# `GET /api/profile` is declared `security: [bearer_auth]`, so it is an operation whose
# Authorization header the generated core would emit if a token were bound.
def profile(api):
    return ProfileApi(api).get_profile()


def test_an_ambient_request_carries_no_authorization_header(configured):
    configured.respond_json(PROFILE)

    result = Client(Ambient()).call(profile, idempotent=True)

    assert result.slug == "j-cole-taylor"
    sent = configured.requests[-1]
    assert "authorization" not in sent.headers
    assert sent.headers["x-temper-surface"] == "sdk"


def test_an_outer_token_does_not_leak_into_an_ambient_call(configured):
    # The token lives in a ContextVar. An ambient call that merely skipped binding one
    # would send whatever an enclosing `with_token` had bound.
    configured.respond_json(PROFILE)

    with temper.with_token("outer"):
        Client(Ambient()).call(profile, idempotent=True)
        # ...and the enclosing scope gets its token back afterwards.
        assert temper.current_token() == "outer"

    assert "authorization" not in configured.requests[-1].headers


def test_an_ambient_401_is_the_servers_answer_untouched(configured):
    configured.always(status=401, body='{"error":{"message":"the proxy attached nothing"}}')

    with pytest.raises(Unauthorized) as excinfo:
        Client(Ambient()).call(profile, idempotent=True)

    assert str(excinfo.value) == "the proxy attached nothing"
    assert len(configured.requests) == 1


@pytest.mark.parametrize("name", ["Authorization", "authorization"])
def test_an_ambient_call_strips_an_authorization_header_the_caller_supplied(configured, name):
    # The shared fixture's rule: a request that leaves carrying its own Authorization
    # header is not ambient. Header names are case-insensitive on the wire.
    configured.respond_json(PROFILE)

    Client(Ambient()).call(
        lambda api: ProfileApi(api).get_profile(_headers={name: "Bearer smuggled"}),
        idempotent=True,
    )

    assert "authorization" not in configured.requests[-1].headers


def test_temper_auth_in_the_environment_does_not_change_a_bearer_client(configured, monkeypatch):
    # The package never reads TEMPER_AUTH: choosing a credential is the caller's job.
    monkeypatch.setenv("TEMPER_AUTH", "ambient")
    configured.respond_json(PROFILE)

    Client(BearerToken("tok")).call(profile, idempotent=True)

    assert configured.requests[-1].headers["authorization"] == "Bearer tok"


def test_a_call_with_nothing_bound_keeps_a_caller_supplied_authorization(configured):
    # Only the Ambient marker strips. An unbound context holds None, and a generated API
    # reached outside Client.call with nothing bound sends the header its caller passed.
    configured.respond_json(PROFILE)

    ProfileApi(temper.api_client()).get_profile(_headers={"Authorization": "Bearer x"})

    assert configured.requests[-1].headers["authorization"] == "Bearer x"


def test_ambient_cannot_be_subclassed():
    # A static witness. mypy runs over tests/ in strict mode, which reports an unused
    # ignore, so this one becomes an error the day Ambient stops being @final: a subclass
    # could then carry a token() and pass for a credential where Ambient is checked.
    class Lookalike(Ambient):  # type: ignore[misc]
        pass

    assert Lookalike.__mro__[1] is Ambient


def test_ambient_is_not_a_credential():
    # Only Ambient may mean "no token". If it satisfied the Credentials protocol, a
    # caller could pass it anywhere a token is expected and get a None where a string
    # was promised.
    assert not isinstance(Ambient(), Credentials)
    assert isinstance(BearerToken("tok"), Credentials)


def test_ambient_holds_nothing_to_print():
    assert repr(Ambient()) == "Ambient()"
