-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Tokens a console admin mints carry this stamp; it is replaced when the user is demoted or
-- disabled, which ends the tokens minted before.
ALTER TABLE console_users ADD COLUMN issuer_stamp TEXT NOT NULL DEFAULT '';
