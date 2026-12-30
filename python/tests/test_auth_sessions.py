from __future__ import annotations

import asyncio
import sqlite3

import pytest
from fastapi import HTTPException

from mai.app import server
from mai.app.access import AccessPolicy, UserInfo
from mai.app.auth_sessions import AuthSessionStore


def policy(password="secret"):
    return AccessPolicy(
        owners={"owner": UserInfo("owner", password, "owner-db"),
                "owner-b": UserInfo("owner-b", "secret-b", "owner-b-db")},
        trials={"trial": UserInfo("trial", "trial-secret", "trial-db")},
    )


@pytest.fixture
def store(tmp_path, monkeypatch):
    auth = AuthSessionStore(tmp_path / "sessions.sqlite3", policy())
    monkeypatch.setattr(server, "_auth_sessions", auth)
    return auth


@pytest.mark.parametrize("user", ["owner", "trial"])
def test_same_account_replaces_existing_token(store, user):
    principal = store.policy.configured_principal(user)
    first = server._store_login_session(principal)
    second = server._store_login_session(principal)
    assert first != second
    assert store.get(first) is None
    assert store.get(second) == principal


def test_other_accounts_unaffected(store):
    tokens = {user: store.issue(store.policy.configured_principal(user))
              for user in ("owner", "owner-b", "trial")}
    store.issue(store.policy.configured_principal("owner"))
    assert store.get(tokens["owner"]) is None
    for user in ("owner-b", "trial"):
        assert store.get(tokens[user]) == store.policy.configured_principal(user)


def test_reopen_db_and_logout(store, monkeypatch):
    principal = store.policy.configured_principal("owner")
    token = server._store_login_session(principal)
    other = store.issue(store.policy.configured_principal("owner-b"))
    reopened = AuthSessionStore(store.path, policy())
    monkeypatch.setattr(server, "_auth_sessions", reopened)
    assert server._principal_from_authorization("Bearer " + token) == (token, principal)
    assert asyncio.run(server.logout(authorization="Bearer " + token)) == {"logged_out": True}
    assert AuthSessionStore(store.path, policy()).get(token) is None
    assert reopened.get(other) is not None
    with pytest.raises(HTTPException) as exc:
        server._principal_from_authorization("Bearer " + token)
    assert exc.value.status_code == 401
    assert exc.value.headers["X-MAI-Auth-Invalid"] == "1"


def test_db_does_not_store_bearer_or_password_and_changed_password_revokes(store):
    token = store.issue(store.policy.configured_principal("owner"))
    with sqlite3.connect(store.path) as db:
        row = db.execute("SELECT * FROM auth_sessions").fetchone()
    assert token not in row and "secret" not in row
    assert AuthSessionStore(store.path, policy("changed")).get(token) is None
    assert store.get(token) is None


def test_role_or_account_change_revokes(store):
    token = store.issue(store.policy.configured_principal("owner"))
    changed = AccessPolicy(owners={"owner-b": UserInfo("owner-b", "secret-b", "owner-b-db")},
                           trials={"owner": UserInfo("owner", "secret", "owner-db")})
    assert AuthSessionStore(store.path, changed).get(token) is None
