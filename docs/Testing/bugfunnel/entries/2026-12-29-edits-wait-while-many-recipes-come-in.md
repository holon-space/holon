---
id: 2026-12-29-edits-wait-while-many-recipes-come-in
date: 2026-12-29
gap: COVERAGE
secondary: ENVIRONMENT
model: UNMODELLED
status: FIXED
summary: >-
  In a vault with very many recipes, the new file sync held back the start,
  edits of org pages and a quit until it had worked on the recipes.
---

## Bug
Found before the landing of the new file sync (#1987), by a trial with a large
vault outside the test suite. With very many recipes in the vault:

- the start waited for a look at each recipe, at each start;
- an edit of an org page waited much longer than with the old file sync;
- a new page got its file only after the first look at each recipe;
- a quit reached its time limit and ended with an error;
- the page of a deleted or renamed file stayed as it was, and a new file whose
  text names no page was not taken in, until each recipe was read.

No text was lost.

## Root cause
A file that Holon only reads had the same place as one that it writes too. The
end of the start waited for the first look at each file. All the changes until
then went into the database together, and an edit waited behind them. Then four
recipes at once wrote their rows, and each such write reads the rows of all
recipes. A stop waited until no file owed any rows, though the record of a file
keeps what it owes.

## Missing piece
COVERAGE: no test had a file that Holon only reads whose work takes long.
ENVIRONMENT: no vault of a test has more than a few recipes.
Model: no spec speaks of how many looks and follows run at once.

## Remedy
The start waits only for files that Holon writes too. All files that it only
reads share one turn (`OnlyReadTurn`), and a stop waits for no more of them than
the one that runs. A new page waits for no recipe: the page of a recipe is known
from its path (`OnlyReadPage`). A recipe that a person changes goes before the
backlog, and takes at most every second turn. A recipe never names the page of
another file, so nobody waits for its text to learn where a page went, and
unread recipes do not hide that all other files left the vault together.
`a_backlog_of_recipes_holds_back_no_start_no_edit_and_no_stop` draws such files
beside edits, new, moved and deleted files, changed and deleted recipes, a call
that hangs and a stop.
