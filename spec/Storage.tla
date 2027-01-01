------------------------------ MODULE Storage ------------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS SyncWrites, MaxWrites, MaxFile, MaxTree, MaxColumns, MaxSegments,
          MaxInode

VARIABLES
    files, dir, dirDisk, depth, unsyncedFolders,
    pc, root, schema, change, target, unwritten, saved, log, logDurable,
    poisoned,
    nextWrite, accepted, pending

entries == <<dir, dirDisk>>
folders == <<depth, unsyncedFolders>>
disk == <<files, entries, folders>>
definitions == <<schema, change>>
process ==
    <<root, definitions, target, unwritten, saved, log, logDurable, poisoned>>
ghost == <<nextWrite, accepted, pending>>
vars == <<disk, pc, process, ghost>>

-----------------------------------------------------------------------------

RootName == 0
SegmentName(id) == id
LogName(id) == MaxFile + id
Names == 0..2 * MaxFile
Inodes == 1..MaxInode
Trees == 1..MaxTree
SchemaTree == MaxTree + 1
AllTrees == Trees \cup {SchemaTree}
DatabaseFolder == 2
NoFile == 0
NoTree == 0

Torn == [kind |-> "torn"]
Missing == [kind |-> "missing"]
Frame(row, trees, definition, durable) ==
    [kind |-> "frame", row |-> row, trees |-> trees, schema |-> definition,
     durable |-> durable]
Segment(rows, definition) ==
    [kind |-> "segment", rows |-> rows, schema |-> definition]
FirstRoot ==
    [kind |-> "root", wal |-> 1, nextFile |-> 2,
     segments |-> [t \in AllTrees |-> {}]]
NoRoot == [FirstRoot EXCEPT !.kind = "none"]
FirstSchema ==
    [kind |-> "schema", nextTree |-> 1, table |-> NoTree, index |-> NoTree,
     columns |-> 1]
NoSchema == [FirstSchema EXCEPT !.kind = "none"]
NoRow == [write |-> 0, columns |-> 0]

Max(a, b) == IF a > b THEN a ELSE b
Least(set) == CHOOSE a \in set : \A b \in set : a <= b
Greatest(set) == CHOOSE a \in set : \A b \in set : a >= b

-----------------------------------------------------------------------------

EmptyFile == [data |-> <<>>, disk |-> <<>>]

AppendBlock(file, block) ==
    LET position == Len(file.data) + 1
        before(i) == IF i <= Len(file.disk) THEN file.disk[i] ELSE {Missing}
    IN  [data |-> Append(file.data, block),
         disk |-> [i \in 1..Max(Len(file.disk), position) |->
                      IF i = position
                      THEN before(i) \cup {block, Torn}
                      ELSE before(i)]]

Truncate(file, size) ==
    [data |-> SubSeq(file.data, 1, size),
     disk |-> [i \in 1..Len(file.disk) |->
                  IF i > size
                  THEN file.disk[i] \cup {Missing}
                  ELSE file.disk[i]]]

Synced(data) == [data |-> data, disk |-> [i \in 1..Len(data) |-> {data[i]}]]

Sync(file) == Synced(file.data)

RECURSIVE Choices(_)
Choices(options) ==
    IF options = <<>>
    THEN {<<>>}
    ELSE {Append(rest, block) :
             rest \in Choices(SubSeq(options, 1, Len(options) - 1)),
             block \in options[Len(options)]}

WithHoles(blocks) ==
    LET present == {i \in 1..Len(blocks) : blocks[i] # Missing}
        size == IF present = {}
                THEN 0
                ELSE CHOOSE i \in present : \A j \in present : j <= i
    IN  [i \in 1..size |-> IF blocks[i] = Missing THEN Torn ELSE blocks[i]]

Survivors(file) == {Synced(WithHoles(blocks)) : blocks \in Choices(file.disk)}

RECURSIVE VaryNames(_)
VaryNames(names) ==
    IF names = {}
    THEN {dir}
    ELSE LET name == Least(names)
         IN  {[rest EXCEPT ![name] = inode] :
                 rest \in VaryNames(names \ {name}),
                 inode \in dirDisk[name]}

DirectoryChoices == VaryNames({n \in Names : dirDisk[n] # {dir[n]}})

RECURSIVE VaryFiles(_, _)
VaryFiles(inodes, kept) ==
    IF inodes = {}
    THEN {[i \in Inodes |-> IF i \in kept THEN files[i] ELSE EmptyFile]}
    ELSE LET inode == Least(inodes)
         IN  {[rest EXCEPT ![inode] = file] :
                 rest \in VaryFiles(inodes \ {inode}, kept),
                 file \in Survivors(files[inode])}

FileChoices(kept) ==
    VaryFiles({i \in kept : files[i] # Sync(files[i])}, kept)

-----------------------------------------------------------------------------

Linked == {dir[n] : n \in Names} \ {NoFile}

Referenced ==
    (Linked \cup (UNION {dirDisk[n] : n \in Names}) \cup {saved, log})
        \ {NoFile}

FreshInode == Least(Inodes \ Referenced)

Link(name, inode) ==
    /\ dir' = [dir EXCEPT ![name] = inode]
    /\ dirDisk' = [dirDisk EXCEPT ![name] = @ \cup {inode}]

Unlink(name) ==
    LET inode == dir[name]
        sameAsOlderVersion ==
            \E older \in dirDisk[name] \ (Linked \cup {NoFile}) :
                files[older].disk = files[inode].disk
    IN  /\ dir' = [dir EXCEPT ![name] = NoFile]
        /\ dirDisk' = [dirDisk EXCEPT ![name] =
               (IF sameAsOlderVersion THEN @ \ {inode} ELSE @) \cup {NoFile}]

SyncDirectory ==
    /\ dirDisk' = [n \in Names |-> {dir[n]}]
    /\ UNCHANGED <<files, dir, folders>>

WriteFile(name, block) ==
    IF dir[name] = NoFile
    THEN /\ files' = [files EXCEPT ![FreshInode] = AppendBlock(EmptyFile, block)]
         /\ Link(name, FreshInode)
         /\ UNCHANGED folders
    ELSE /\ files' = [files EXCEPT ![dir[name]] =
                         AppendBlock(Truncate(@, 0), block)]
         /\ UNCHANGED <<entries, folders>>

OpenOrCreate(name) ==
    IF dir[name] = NoFile
    THEN /\ files' = [files EXCEPT ![FreshInode] = EmptyFile]
         /\ Link(name, FreshInode)
         /\ UNCHANGED folders
    ELSE UNCHANGED disk

SyncFile(inode) ==
    /\ files' = [files EXCEPT ![inode] = Sync(@)]
    /\ UNCHANGED <<entries, folders>>

-----------------------------------------------------------------------------

LogFrames == {files[log].data[i] : i \in 1..Len(files[log].data)}

LogRows(tree) == {f.row : f \in {g \in LogFrames : tree \in g.trees}}

SegmentRows(tree) ==
    UNION {files[dir[SegmentName(id)]].data[1].rows :
              id \in root.segments[tree]}

TreeRows(tree) == SegmentRows(tree) \cup LogRows(tree)

LiveTrees(definition) == {definition.table, definition.index} \ {NoTree}

TableRows == IF schema.table = NoTree THEN {} ELSE TreeRows(schema.table)

LogHasSchema == \E f \in LogFrames : f.schema # NoSchema

StoredSchema ==
    LET data == files[log].data
        stored == root.segments[SchemaTree]
    IN  IF LogHasSchema
        THEN data[Greatest({i \in 1..Len(data) :
                               data[i].schema # NoSchema})].schema
        ELSE IF stored = {}
        THEN FirstSchema
        ELSE files[dir[SegmentName(Greatest(stored))]].data[1].schema

LiveNames(r) ==
    {RootName, LogName(r.wal)}
        \cup {SegmentName(id) : id \in UNION {r.segments[t] : t \in AllTrees}}

Stale(r) == {n \in Names : dir[n] # NoFile /\ n \notin LiveNames(r)}

NoDatabase ==
    [exists |-> FALSE, table |-> NoTree, index |-> NoTree, columns |-> 0,
     rows |-> {}]

State(c, rows) ==
    [exists |-> TRUE, table |-> c.table, index |-> c.index,
     columns |-> c.columns, rows |-> rows]

Current == State(schema, TableRows)

Allowed == {accepted[i] : i \in 1..Len(accepted)} \cup pending

Ready == pc = "idle" /\ ~poisoned

-----------------------------------------------------------------------------

DatabaseFound == depth = DatabaseFolder /\ dir[RootName] # NoFile

BeginCreate ==
    /\ pc = "down"
    /\ ~DatabaseFound
    /\ IF NoDatabase \in Allowed /\ \A n \in Names : dir[n] = NoFile
       THEN /\ pc' = "sync existing folder"
            /\ accepted' = <<NoDatabase>>
            /\ pending' = {State(FirstSchema, {})}
       ELSE /\ pc' = "unreadable"
            /\ UNCHANGED <<accepted, pending>>
    /\ UNCHANGED <<disk, process, nextWrite>>

SyncExistingFolder ==
    /\ pc = "sync existing folder"
    /\ unsyncedFolders' = unsyncedFolders \ {depth}
    /\ pc' = "create folder"
    /\ UNCHANGED <<files, entries, depth, process, ghost>>

CreateFolder ==
    /\ pc = "create folder"
    /\ depth < DatabaseFolder
    /\ depth' = depth + 1
    /\ unsyncedFolders' = unsyncedFolders \cup {depth + 1}
    /\ pc' = "sync folder"
    /\ UNCHANGED <<files, entries, process, ghost>>

SyncFolder ==
    /\ pc = "sync folder"
    /\ unsyncedFolders' = unsyncedFolders \ {depth}
    /\ pc' = "create folder"
    /\ UNCHANGED <<files, entries, depth, process, ghost>>

FinishFolders ==
    /\ pc = "create folder"
    /\ depth = DatabaseFolder
    /\ target' = FirstRoot
    /\ pc' = "write root"
    /\ UNCHANGED <<disk, root, definitions, unwritten, saved, log, logDurable,
                   poisoned, ghost>>

OpenCreatedDatabase ==
    /\ pc = "adopt root"
    /\ root = NoRoot
    /\ target' = NoRoot
    /\ saved' = NoFile
    /\ pc' = "read root"
    /\ UNCHANGED <<disk, root, definitions, unwritten, log, logDurable,
                   poisoned, ghost>>

Create ==
    \/ BeginCreate
    \/ SyncExistingFolder
    \/ CreateFolder
    \/ SyncFolder
    \/ FinishFolders
    \/ OpenCreatedDatabase

-----------------------------------------------------------------------------

AppendFrame(frame, next) ==
    \E block \in {frame, Torn} :
        /\ files' = [files EXCEPT ![log] = AppendBlock(@, block)]
        /\ pc' = IF block = Torn THEN "truncate log" ELSE next
        /\ poisoned' = (block = Torn)

AppendWrite ==
    /\ Ready
    /\ schema.table # NoTree
    /\ nextWrite <= MaxWrites
    /\ LET row == [write |-> nextWrite, columns |-> schema.columns]
       IN  /\ AppendFrame(Frame(row, LiveTrees(schema), NoSchema, logDurable),
                          "sync write")
           /\ pending' = {State(schema, TableRows \cup {row})}
    /\ nextWrite' = nextWrite + 1
    /\ UNCHANGED <<entries, folders, root, definitions, target, unwritten,
                   saved, log, logDurable, accepted>>

FinishWrite ==
    /\ pc = "sync write"
    /\ IF SyncWrites
       THEN /\ SyncFile(log)
            /\ logDurable' = Len(files[log].data)
            /\ accepted' = <<Current>>
       ELSE /\ accepted' = Append(accepted, Current)
            /\ UNCHANGED <<disk, logDurable>>
    /\ pending' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<root, definitions, target, unwritten, saved, log, poisoned,
                   nextWrite>>

FinishChange ==
    /\ pc = "sync change"
    /\ SyncFile(log)
    /\ logDurable' = Len(files[log].data)
    /\ schema' = change
    /\ change' = NoSchema
    /\ accepted' = <<CHOOSE state \in pending : TRUE>>
    /\ pending' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<root, target, unwritten, saved, log, poisoned, nextWrite>>

FailLogSync ==
    /\ \/ pc = "sync write" /\ SyncWrites
       \/ pc = "sync change"
    /\ pc' = "truncate log"
    /\ poisoned' = TRUE
    /\ UNCHANGED <<disk, root, definitions, target, unwritten, saved, log,
                   logDurable, ghost>>

TruncateFailedWrite ==
    /\ pc = "truncate log"
    /\ files' = [files EXCEPT ![log] = Truncate(@, Len(@.data) - 1)]
    /\ pc' = "sync truncated log"
    /\ UNCHANGED <<entries, folders, process, ghost>>

ReportWriteFailed ==
    /\ pc = "sync truncated log"
    /\ SyncFile(log)
    /\ pending' = {}
    /\ change' = NoSchema
    /\ pc' = "idle"
    /\ UNCHANGED <<root, schema, target, unwritten, saved, log, logDurable,
                   poisoned, nextWrite, accepted>>

ReportWriteUnknown ==
    /\ pc \in {"truncate log", "sync truncated log"}
    /\ change' = NoSchema
    /\ pc' = "idle"
    /\ UNCHANGED <<disk, root, schema, target, unwritten, saved, log,
                   logDurable, poisoned, ghost>>

Write ==
    \/ AppendWrite
    \/ FinishWrite
    \/ FinishChange
    \/ FailLogSync
    \/ TruncateFailedWrite
    \/ ReportWriteFailed
    \/ ReportWriteUnknown

-----------------------------------------------------------------------------

NewIndex(changed) == {changed.index} \ {schema.index, NoTree}

BuildsFiles(changed) == NewIndex(changed) # {} /\ TableRows # {}

DropsFiles(changed) ==
    \E t \in LiveTrees(schema) \ LiveTrees(changed) : root.segments[t] # {}

BeginCheckpoint(changed, changesSchema) ==
    LET live == LiveTrees(changed) \cup {SchemaTree}
        trees ==
            {t \in LiveTrees(changed) : LogRows(t) # {}}
                \cup (IF BuildsFiles(changed) THEN NewIndex(changed) ELSE {})
                \cup (IF changesSchema \/ LogHasSchema
                      THEN {SchemaTree} ELSE {})
    IN  /\ root.nextFile + Cardinality(trees) <= MaxFile
        /\ target' = [root EXCEPT !.segments =
                          [t \in AllTrees |-> IF t \in live THEN @[t] ELSE {}]]
        /\ change' = IF changesSchema THEN changed ELSE NoSchema
        /\ unwritten' = trees
        /\ pc' = IF trees = {} THEN "create log" ELSE "write segment"

BeginFlush ==
    /\ Ready
    /\ files[log].data # <<>>
    /\ BeginCheckpoint(schema, FALSE)
    /\ UNCHANGED <<disk, root, schema, saved, log, logDurable, poisoned,
                   ghost>>

Change(changed, rows) ==
    /\ pending' = {State(changed, rows)}
    /\ \/ /\ ~BuildsFiles(changed)
          /\ ~DropsFiles(changed)
          /\ AppendFrame(Frame(NoRow, {}, changed, logDurable), "sync change")
          /\ change' = changed
          /\ UNCHANGED <<entries, folders, target, unwritten>>
       \/ /\ BeginCheckpoint(changed, TRUE)
          /\ UNCHANGED <<disk, poisoned>>
    /\ UNCHANGED <<root, schema, saved, log, logDurable, nextWrite, accepted>>

CreateTable ==
    /\ Ready
    /\ schema.table = NoTree
    /\ schema.nextTree <= MaxTree
    /\ Change([schema EXCEPT !.table = schema.nextTree, !.columns = 1,
                             !.nextTree = @ + 1],
              {})

DropTable ==
    /\ Ready
    /\ schema.table # NoTree
    /\ Change([schema EXCEPT !.table = NoTree, !.index = NoTree,
                             !.columns = 1],
              {})

AlterColumns ==
    /\ Ready
    /\ schema.table # NoTree
    /\ schema.columns < MaxColumns
    /\ Change([schema EXCEPT !.columns = @ + 1], TableRows)

CreateIndex ==
    /\ Ready
    /\ schema.table # NoTree
    /\ schema.index = NoTree
    /\ schema.nextTree <= MaxTree
    /\ Change([schema EXCEPT !.index = schema.nextTree, !.nextTree = @ + 1],
              TableRows)

DropIndex ==
    /\ Ready
    /\ schema.index # NoTree
    /\ Change([schema EXCEPT !.index = NoTree], TableRows)

WriteSegment ==
    /\ pc = "write segment"
    /\ LET tree == Least(unwritten)
           id == target.nextFile
           existing == root.segments[tree]
           compact == existing = {} \/ Cardinality(existing) >= MaxSegments
           building == change # NoSchema /\ tree \in NewIndex(change)
           rows == IF tree = SchemaTree THEN {}
                   ELSE IF building THEN TableRows
                   ELSE IF compact THEN TreeRows(tree)
                   ELSE LogRows(tree)
           definition == IF tree # SchemaTree THEN NoSchema
                         ELSE IF change # NoSchema THEN change
                         ELSE schema
       IN  /\ WriteFile(SegmentName(id), Segment(rows, definition))
           /\ target' = [target EXCEPT
                  !.segments[tree] = IF compact THEN {id} ELSE @ \cup {id},
                  !.nextFile = id + 1]
           /\ unwritten' = unwritten \ {tree}
    /\ pc' = "sync segment"
    /\ UNCHANGED <<root, definitions, saved, log, logDurable, poisoned, ghost>>

SyncSegment ==
    /\ pc = "sync segment"
    /\ SyncFile(dir[SegmentName(target.nextFile - 1)])
    /\ pc' = IF unwritten # {} THEN "write segment" ELSE "create log"
    /\ UNCHANGED <<process, ghost>>

ReportSegmentFailed ==
    /\ pc = "sync segment"
    /\ IF change # NoSchema /\ BuildsFiles(change)
       THEN /\ Unlink(SegmentName(target.nextFile - 1))
            /\ UNCHANGED <<files, folders>>
       ELSE UNCHANGED disk
    /\ target' = NoRoot
    /\ change' = NoSchema
    /\ unwritten' = {}
    /\ pending' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<root, schema, saved, log, logDurable, poisoned, nextWrite,
                   accepted>>

CreateLog ==
    /\ pc = "create log"
    /\ OpenOrCreate(LogName(target.nextFile))
    /\ target' = [target EXCEPT !.wal = target.nextFile, !.nextFile = @ + 1]
    /\ pc' = "sync log"
    /\ UNCHANGED <<root, definitions, unwritten, saved, log, logDurable,
                   poisoned, ghost>>

SyncLog ==
    /\ pc = "sync log"
    /\ SyncFile(log)
    /\ logDurable' = Len(files[log].data)
    /\ pc' = "write root"
    /\ UNCHANGED <<root, definitions, target, unwritten, saved, log, poisoned,
                   ghost>>

WriteRoot ==
    /\ pc = "write root"
    /\ files' = [files EXCEPT ![FreshInode] = AppendBlock(EmptyFile, target)]
    /\ saved' = FreshInode
    /\ pc' = "sync root"
    /\ UNCHANGED <<entries, folders, root, definitions, target, unwritten, log,
                   logDurable, poisoned, ghost>>

SyncRoot ==
    /\ pc = "sync root"
    /\ SyncFile(saved)
    /\ pc' = "sync names before rename"
    /\ UNCHANGED <<process, ghost>>

SyncNamesBeforeRename ==
    /\ pc = "sync names before rename"
    /\ SyncDirectory
    /\ pc' = "rename root"
    /\ UNCHANGED <<process, ghost>>

RenameRoot ==
    /\ pc = "rename root"
    /\ Link(RootName, saved)
    /\ pc' = "sync names after rename"
    /\ UNCHANGED <<files, folders, process, ghost>>

SyncNamesAfterRename ==
    /\ pc = "sync names after rename"
    /\ SyncDirectory
    /\ pc' = "adopt root"
    /\ UNCHANGED <<process, ghost>>

AdoptRoot ==
    /\ pc = "adopt root"
    /\ root # NoRoot
    /\ root' = target
    /\ schema' = IF change = NoSchema THEN schema ELSE change
    /\ change' = NoSchema
    /\ log' = dir[LogName(target.wal)]
    /\ logDurable' = 0
    /\ target' = NoRoot
    /\ saved' = NoFile
    /\ accepted' = IF pending = {}
                   THEN <<accepted[Len(accepted)]>>
                   ELSE <<CHOOSE state \in pending : TRUE>>
    /\ pending' = {}
    /\ pc' = "discard files"
    /\ UNCHANGED <<disk, unwritten, poisoned, nextWrite>>

DiscardFile ==
    /\ pc = "discard files"
    /\ Stale(root) # {}
    /\ Unlink(Least(Stale(root)))
    /\ UNCHANGED <<files, folders, pc, process, ghost>>

FinishDiscard ==
    /\ pc = "discard files"
    /\ pc' = "idle"
    /\ UNCHANGED <<disk, process, ghost>>

StopInstall ==
    /\ root # NoRoot
    /\ pc' = "idle"
    /\ poisoned' = TRUE
    /\ target' = NoRoot
    /\ change' = NoSchema
    /\ saved' = NoFile
    /\ UNCHANGED <<disk, root, schema, unwritten, log, logDurable, nextWrite,
                   accepted>>

ReportInstallFailed ==
    /\ pc \in {"sync log", "write root", "sync root",
               "sync names before rename"}
    /\ StopInstall
    /\ pending' = {}

ReportInstallUnknown ==
    /\ pc \in {"rename root", "sync names after rename"}
    /\ StopInstall
    /\ UNCHANGED pending

Install ==
    \/ BeginFlush
    \/ CreateTable
    \/ DropTable
    \/ AlterColumns
    \/ CreateIndex
    \/ DropIndex
    \/ WriteSegment
    \/ SyncSegment
    \/ ReportSegmentFailed
    \/ CreateLog
    \/ SyncLog
    \/ WriteRoot
    \/ SyncRoot
    \/ SyncNamesBeforeRename
    \/ RenameRoot
    \/ SyncNamesAfterRename
    \/ AdoptRoot
    \/ DiscardFile
    \/ FinishDiscard
    \/ ReportInstallFailed
    \/ ReportInstallUnknown

-----------------------------------------------------------------------------

Stop ==
    /\ pc' = "down"
    /\ root' = NoRoot
    /\ schema' = NoSchema
    /\ change' = NoSchema
    /\ target' = NoRoot
    /\ unwritten' = {}
    /\ saved' = NoFile
    /\ log' = NoFile
    /\ logDurable' = 0
    /\ poisoned' = FALSE
    /\ UNCHANGED ghost

Kill ==
    /\ pc # "down"
    /\ Stop
    /\ UNCHANGED disk

PowerLoss ==
    /\ \E lost \in SUBSET unsyncedFolders :
          /\ depth' = IF lost = {} THEN depth ELSE Least(lost) - 1
          /\ unsyncedFolders' = {}
          /\ \E names \in IF lost = {}
                          THEN DirectoryChoices
                          ELSE {[n \in Names |-> NoFile]} :
                /\ dir' = names
                /\ dirDisk' = [n \in Names |-> {names[n]}]
                /\ files' \in
                       FileChoices({names[n] : n \in Names} \ {NoFile})
    /\ Stop

-----------------------------------------------------------------------------

Holds(name, kind) ==
    /\ dir[name] # NoFile
    /\ Len(files[dir[name]].data) = 1
    /\ files[dir[name]].data[1].kind = kind

ReadRoot ==
    /\ pc \in {"down", "read root"}
    /\ DatabaseFound
    /\ IF Holds(RootName, "root")
       THEN /\ root' = files[dir[RootName]].data[1]
            /\ pc' = "sync names before cleanup"
       ELSE /\ pc' = "unreadable"
            /\ UNCHANGED root
    /\ UNCHANGED <<disk, definitions, target, unwritten, saved, log, logDurable,
                   poisoned, ghost>>

SyncNamesBeforeCleanup ==
    /\ pc = "sync names before cleanup"
    /\ SyncDirectory
    /\ pc' = "remove stale files"
    /\ UNCHANGED <<process, ghost>>

RemoveStaleFile ==
    /\ pc = "remove stale files"
    /\ Stale(root) # {}
    /\ Unlink(Least(Stale(root)))
    /\ UNCHANGED <<files, folders, pc, process, ghost>>

OpenFiles ==
    /\ pc = "remove stale files"
    /\ Stale(root) = {}
    /\ IF \A t \in AllTrees : \A id \in root.segments[t] :
             Holds(SegmentName(id), "segment")
       THEN /\ OpenOrCreate(LogName(root.wal))
            /\ log' = dir'[LogName(root.wal)]
            /\ pc' = "sync names after open"
       ELSE /\ pc' = "unreadable"
            /\ UNCHANGED <<disk, log>>
    /\ UNCHANGED <<root, definitions, target, unwritten, saved, logDurable,
                   poisoned, ghost>>

SyncNamesAfterOpen ==
    /\ pc = "sync names after open"
    /\ SyncDirectory
    /\ pc' = "replay log"
    /\ UNCHANGED <<process, ghost>>

ReplayLog ==
    /\ pc = "replay log"
    /\ LET data == files[log].data
           valid(i) == data[i].kind = "frame"
           length == CHOOSE n \in 0..Len(data) :
                         /\ \A i \in 1..n : valid(i)
                         /\ n < Len(data) => ~valid(n + 1)
           damaged == \E i \in length + 1..Len(data) :
                          valid(i) /\ data[i].durable > length
       IN  IF damaged
           THEN /\ pc' = "unreadable"
                /\ UNCHANGED files
           ELSE /\ files' = [files EXCEPT ![log] = Truncate(@, length)]
                /\ pc' = "sync replayed log"
    /\ UNCHANGED <<entries, folders, process, ghost>>

SyncReplayedLog ==
    /\ pc = "sync replayed log"
    /\ SyncFile(log)
    /\ logDurable' = Len(files[log].data)
    /\ schema' = StoredSchema
    /\ pc' = IF \A t \in Trees \ LiveTrees(StoredSchema) :
                   root.segments[t] = {}
             THEN "recovered"
             ELSE "unreadable"
    /\ UNCHANGED <<root, change, target, unwritten, saved, log, poisoned,
                   ghost>>

FinishRecovery ==
    /\ pc = "recovered"
    /\ accepted' = <<Current>>
    /\ pending' = {}
    /\ pc' = "idle"
    /\ UNCHANGED <<disk, process, nextWrite>>

FailOpening ==
    /\ pc \in {"read root", "sync names before cleanup",
               "remove stale files", "sync names after open", "replay log",
               "sync replayed log"}
    /\ Stop
    /\ UNCHANGED disk

Recover ==
    \/ ReadRoot
    \/ SyncNamesBeforeCleanup
    \/ RemoveStaleFile
    \/ OpenFiles
    \/ SyncNamesAfterOpen
    \/ ReplayLog
    \/ SyncReplayedLog
    \/ FinishRecovery
    \/ FailOpening

-----------------------------------------------------------------------------

Init ==
    /\ files = [i \in Inodes |-> EmptyFile]
    /\ dir = [n \in Names |-> NoFile]
    /\ dirDisk = [n \in Names |-> {NoFile}]
    /\ depth = 0
    /\ unsyncedFolders = {}
    /\ pc = "down"
    /\ root = NoRoot
    /\ schema = NoSchema
    /\ change = NoSchema
    /\ target = NoRoot
    /\ unwritten = {}
    /\ saved = NoFile
    /\ log = NoFile
    /\ logDurable = 0
    /\ poisoned = FALSE
    /\ nextWrite = 1
    /\ accepted = <<NoDatabase>>
    /\ pending = {}

Next == Create \/ Write \/ Install \/ Recover \/ Kill \/ PowerLoss

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------

AlwaysReadable == pc # "unreadable"

RecoversAllowedState == pc = "recovered" => Current \in Allowed

IndexMatchesTable ==
    (pc = "recovered" \/ Ready) /\ schema.index # NoTree =>
        TreeRows(schema.index) = TreeRows(schema.table)

RowsHaveKnownColumns ==
    pc = "recovered" \/ Ready =>
        \A row \in TableRows : row.columns <= schema.columns

MemoryMatchesLastChange == Ready => Current = accepted[Len(accepted)]

View ==
    <<[i \in Inodes |-> IF i \in Referenced THEN files[i] ELSE EmptyFile],
      entries, folders, pc, process, ghost>>

=============================================================================
