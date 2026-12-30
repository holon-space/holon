--------------------------- MODULE FileSlotStale ---------------------------
(***************************************************************************)
(* A program reads the page, keeps that text, and saves it later by a      *)
(* rename with one line changed, also after Holon wrote the page (#2082).  *)
(* Each write puts the text that it took off the path into a place that    *)
(* only the clock empties, apart from the slot files. Rule C: per line,    *)
(* the newest of these texts (and the synced one) that brought in a word   *)
(* which the line of the page shows was read; the newer words of the       *)
(* synced text that the page lacks go into a told copy.                    *)
(***************************************************************************)
EXTENDS FileSlot
CONSTANTS
    KeepOld,   \* the rule
    HolonAdds, \* Holon can add a line where the page has none
    SameLine,  \* the program can also change the line whose word Holon changed
    K          \* planted: the place keeps only the last K texts (0: no limit)
VARIABLES took,    \* the came-off texts: [t: text before the write, a: Holon's text of the write, n: its number]
          dropped, \* planted: texts that the limit K dropped before their clock ran out
          nw,      \* the number of the last write that took a text off
          fill,    \* for each slot: the number of the write that filled it
          read,    \* the text that the program keeps; Empty: it keeps none
          told,    \* the words that this rule kept in a told copy
          blind,   \* the told words of a line that showed no word that any known text brought in
          unseen,  \* the words of the last sync that a program's kept text lacked when it saved it
          late,    \* a program saved a text whose clock ran out, or another save came over it before Holon read it
          unread   \* a program saved its old text, and Holon did not read the page since
varsS == <<vars, took, dropped, nw, fill, read, told, blind, unseen, late, unread>>

InitS == Init /\ took = {} /\ dropped = {} /\ nw = 0 /\ fill = [k \in Slots |-> 0]
         /\ read = Empty /\ told = {} /\ blind = {} /\ unseen = {} /\ late = FALSE /\ unread = FALSE

Oldest(E) == CHOOSE e \in E : \A f \in E : e.n <= f.n
Newest(E) == CHOOSE e \in E : \A f \in E : e.n >= f.n

(* Rule C on line b of the text c. E: the came-off texts to ask, o: the synced text (the newest). *)
Brought(E, e, b) == LET before == {f \in E : f.n < e.n} IN
                    e.t[b] \ (IF before = {} THEN {} ELSE Newest(before).t[b])
Shows(E, c, b) == {e \in E : Brought(E, e, b) \cap c[b] # {}}
ReadText(E, c, b) == IF Shows(E, c, b) = {} THEN Oldest(E) ELSE Newest(Shows(E, c, b))
(* Only Holon's words: those of its newest write (also the one of the slot) that the synced text still has *)
Lost(E, c, o, b) == LET A == E \cup {[t |-> o, a |-> o, n |-> nw + 1]} IN
                    IF E = {} THEN {} ELSE ((o[b] \cap Newest(took).a[b]) \ ReadText(A, c, b).t[b]) \ c[b]
LostAll(E, c, o) == UNION {Lost(E, c, o, b) : b \in Blocks}
BlindAll(E, c, o) == UNION {IF Shows(E \cup {[t |-> o, a |-> o, n |-> nw + 1]}, c, b) = {} THEN Lost(E, c, o, b) ELSE {} : b \in Blocks}
Asked(k) == {e \in took : k = "none" \/ e.n # fill[k]}
Keep(c, o, k) == /\ told' = (IF KeepOld THEN told \cup LostAll(Asked(k), c, o) ELSE told)
                 /\ blind' = (IF KeepOld THEN blind \cup BlindAll(Asked(k), c, o) ELSE blind)

(* The program reads a whole page and keeps the text *)
ReadOld ==
    /\ there /\ fd = "none" /\ page # Empty /\ Cut \notin Vals(page) /\ read' = page
    /\ UNCHANGED <<vars, told, blind, unseen, late, unread>>

(* It saves its old text with one line changed, by a rename. Only a word that it saw is replaced by it. *)
StaleSave(b, v) ==
    /\ read # Empty /\ read[b] # {} /\ Outside(v) /\ v \in {0, next} /\ (SameLine \/ read[b] = rec.base[b])
    /\ page' = Edit(read, b, v) /\ buf' = page' /\ replaced' = replaced \cup read[b]
    /\ there' = TRUE /\ own' = FALSE /\ UNCHANGED <<fd, how, pend>>
    /\ read' = Empty /\ UNCHANGED <<told, blind>> /\ unread' = TRUE /\ unseen' = unseen \cup (Vals(rec.base) \ Vals(read))
    /\ late' = (late \/ (read # rec.base /\ ~\E e \in took \cup dropped : e.t = read))

UserAddsInHolon(b) ==
    /\ HolonAdds /\ nh < MaxHolon /\ store[b] = 0
    /\ store' = [store EXCEPT ![b] = next] /\ typed' = typed \cup {next}
    /\ next' = next + 1 /\ nh' = nh + 1
    /\ UNCHANGED <<saved, disk, rec, drec, need, phase, out, kept, replaced, gone, nf, nc>>

(* Nothing waits on a text that no take-in read yet *)
Settled == (rec.open \/ page = rec.base) /\ \A i \in Slots : Decided(i)
RemoveSlotS(k) == RemoveSlot(k) /\ (KeepOld => Settled)
(* The clock: the oldest came-off text goes *)
Expire == /\ took \cup dropped # {} /\ (KeepOld => Settled)
          /\ LET m == Oldest(took \cup dropped).n IN
             took' = {e \in took : e.n # m} /\ dropped' = {e \in dropped : e.n # m}
          /\ UNCHANGED <<vars, nw, fill, read, told, blind, unseen, late, unread>>
Rest == UNCHANGED <<read, told, blind, unseen, late, unread>>
ReadS == Read /\ UNCHANGED <<read, unseen, late>> /\ unread' = FALSE
         /\ IF ~rec.open THEN Keep(page, rec.base, "none") ELSE UNCHANGED <<told, blind>>
(* An old text that a write took off into a slot is asked when the slot is taken in *)
TakeSlotS(k) == TakeSlot(k) /\ UNCHANGED <<read, unseen, late, unread>>
    /\ Keep(slot[k], rec.mark[IF OwnOld THEN k ELSE rec.at].old, k)
HolonS == \/ (\/ SaveStore \/ SaveRecord \/ DecideWrite \/ Create \/ Write1 \/ Write2 \/ Settle
              \/ \E k \in Slots : RemoveSlotS(k)) /\ Rest
          \/ TakeOff /\ UNCHANGED <<read, told, blind, unseen, late>> /\ unread' = FALSE
          \/ \E k \in Slots : TakeSlotS(k)
          \/ ReadS
(* Another save over an old text that Holon did not read yet hides it: no take-in compares it *)
Hides == UNCHANGED <<read, told, blind, unseen, unread>> /\ late' = (late \/ unread)
UserS == \/ (\E b \in Blocks, v \in {0, next} : UserInHolon(b, v)) /\ Rest
         \/ (\E b \in Blocks, v \in {0, next} : SaveByRename(b, v) \/ OpenAndEmpty(b, v) \/ Open(b, v)) /\ Hides
         \/ (\E b \in Blocks : AddLine(b)) /\ Hides
         \/ Delete /\ Hides
         \/ ReadOld
         \/ \E b \in Blocks : (UserAddsInHolon(b) /\ Rest) \/ \E v \in {0, next} : StaleSave(b, v)
(* The write that fills a slot puts the text that Holon had there into the place *)
Off == LET new == {k \in Slots : slotThere'[k] /\ ~slotThere[k]} IN
       IF new = {} THEN UNCHANGED <<took, dropped, nw, fill>>
       ELSE LET k == CHOOSE k \in new : TRUE
                e == [t |-> rec'.mark[k].old, a |-> rec'.new, n |-> nw + 1]
                full == K > 0 /\ Cardinality(took) >= K
            IN /\ took' = (IF full THEN took \ {Oldest(took)} ELSE took) \cup {e}
               /\ dropped' = (IF full THEN dropped \cup {Oldest(took)} ELSE dropped)
               /\ nw' = nw + 1 /\ fill' = [fill EXCEPT ![k] = nw + 1]
NextS == \/ /\ \/ HolonS \/ UserS \/ ((Crash \/ (Quiet /\ UNCHANGED vars)) /\ Rest)
               \/ ((WriteOpened \/ \E b \in Blocks, v \in {0, next} : WriteAndGoOn(b, v)) /\ Hides)
            /\ Off
         \/ Expire
SpecS == InitS /\ [][NextS]_varsS

(* A word of Holon is somewhere, in a told copy, or replaced by somebody who saw it; after the clock the old rule stands *)
NoSilentLoss == late \/ \A v \in typed :
    v \in replaced \cup Vals(R(store)) \cup kept \cup told \cup Vals(page) \cup Vals(pend)
         \cup UNION {Vals(slot[k]) : k \in Slots}
(* No copy for a program that had read the word. Named exception: the line showed no word that a known *)
(* text brought in (the program wrote the whole line new, or deleted a line that Holon added).        *)
NoCopyForAReader == told \ blind \subseteq unseen
=============================================================================
