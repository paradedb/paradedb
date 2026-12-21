/* Copyright (c) 2023-2026 ParadeDB, Inc.
 *
 * This file is part of ParadeDB - Postgres for Search and Analytics
 *
 * This program is free software: you can redistribute it and/or modify
 * it under the terms of the GNU Affero General Public License as published by
 * the Free Software Foundation, either version 3 of the License, or
 * (at your option) any later version.
 *
 * This program is distributed in the hope that it will be useful
 * but WITHOUT ANY WARRANTY; without even the implied warranty of
 * MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
 * GNU Affero General Public License for more details.
 *
 * You should have received a copy of the GNU Affero General Public License
 * along with this program. If not, see <http://www.gnu.org/licenses/>.
 */

#pragma once

typedef struct VisibilityHooks
{
	bool		(*participates) (Relation index);
	void		(*inserted) (Relation index, ItemPointer tid, FullTransactionId xid, CommandId cid, uint32 token);
	void		(*retired) (Relation index, ItemPointer root, FullTransactionId xid, CommandId cid);
	void		(*completed) (Relation index, ItemPointer tid, FullTransactionId xid, uint32 token, bool succeeded);
	void		(*vacuum) (Relation index, Relation heap, bool before);
	void		(*validate) (Relation index, ItemPointer root, Snapshot snapshot, bool missing);
	void		(*validation_complete) (Relation index, Snapshot snapshot);
} VisibilityHooks;

extern const VisibilityHooks *paradedb_visibility_hooks(Relation index);
