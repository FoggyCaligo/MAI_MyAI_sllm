"""Local persistent authentication sessions; never store a bearer token in plaintext."""
from __future__ import annotations

import hashlib
import hmac
import secrets
import sqlite3
from contextlib import closing
from pathlib import Path

from .access import AccessDeniedError, AccessPolicy, AccessPrincipal


class AuthSessionStore:
    """One active token per login ID, with account configuration revalidation."""

    def __init__(self, path: str | Path, policy: AccessPolicy):
        self.path = Path(path)
        self.policy = policy
        self.path.parent.mkdir(parents=True, exist_ok=True)
        with closing(self._connect()) as db, db:
            db.execute("""
                CREATE TABLE IF NOT EXISTS auth_sessions (
                    user_id TEXT PRIMARY KEY,
                    token_hash TEXT UNIQUE NOT NULL,
                    db_id TEXT NOT NULL,
                    role TEXT NOT NULL,
                    credential_binding TEXT NOT NULL
                )
            """)

    def _connect(self) -> sqlite3.Connection:
        return sqlite3.connect(self.path, timeout=10)

    @staticmethod
    def _digest(token: str) -> str:
        return hashlib.sha256(token.encode("utf-8")).hexdigest()

    def _binding(self, principal: AccessPrincipal, token: str) -> str:
        # A database copy contains neither the bearer nor a password-verification
        # secret: the binding is keyed by the random bearer presented by the client.
        info = self.policy.owners.get(principal.user_id) or self.policy.trials[principal.user_id]
        return hmac.new(token.encode("utf-8"), info.user_pw.encode("utf-8"), hashlib.sha256).hexdigest()

    def issue(self, principal: AccessPrincipal) -> str:
        if self.policy.configured_principal(principal.user_id) != principal:
            raise AccessDeniedError("account configuration changed")
        token = secrets.token_urlsafe(32)
        with closing(self._connect()) as db, db:
            db.execute(
                "INSERT INTO auth_sessions(user_id,token_hash,db_id,role,credential_binding) "
                "VALUES(?,?,?,?,?) ON CONFLICT(user_id) DO UPDATE SET "
                "token_hash=excluded.token_hash,db_id=excluded.db_id,role=excluded.role,"
                "credential_binding=excluded.credential_binding",
                (principal.user_id, self._digest(token), principal.db_id, principal.role.value,
                 self._binding(principal, token)),
            )
        return token

    def get(self, token: str) -> AccessPrincipal | None:
        with closing(self._connect()) as db:
            row = db.execute(
                "SELECT user_id,db_id,role,credential_binding FROM auth_sessions WHERE token_hash=?",
                (self._digest(token),),
            ).fetchone()
        if row is None:
            return None
        user_id, db_id, role, binding = row
        try:
            principal = self.policy.configured_principal(user_id)
        except AccessDeniedError:
            self.revoke(token)
            return None
        if (principal.db_id != db_id or principal.role.value != role or
                not hmac.compare_digest(binding, self._binding(principal, token))):
            self.revoke(token)
            return None
        return principal

    def revoke(self, token: str) -> None:
        with closing(self._connect()) as db, db:
            db.execute("DELETE FROM auth_sessions WHERE token_hash=?", (self._digest(token),))
