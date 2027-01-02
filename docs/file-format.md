# File format

How torva_db stores a database in its files. The [README](../README.md#files-on-disk) shows which files there are and when they are written.

The format can still change between 0.x releases. This page describes format 1.

Numbers in the binary files are little-endian. `u32` is an unsigned 32-bit number, and checksums are CRC-32.

## `root.json`

```json
{
 "format": 1,
 "wal": 21,
 "next_file_id": 22,
 "segments": {
  "100": [13],
  "101": [14]
 }
}
```

`segments` lists the `.vst` files of each table and index, oldest first. The file is replaced in one step, so a crash leaves either the old one or the new one. Files it doesn't name are leftovers and get deleted.

## `.wal`: the write-ahead log

The file is a list of frames, one per commit. An incomplete frame at the end, left by a crash, is ignored.

| Part of a frame | Type | Meaning |
| --- | --- | --- |
| Marker | 4 bytes | `TWAL` |
| Safe length | `u64` | how much of the file was known to be on disk |
| Payload length | `u32` | |
| Checksum | `u32` | of the frame's position and the safe length, both as `u64`, then the payload |
| Payload | | one section per changed table or index |

A section is the table or index ID (`u32`), its length (`u32`), then its rows. Each row is a schema version, a key length and a value length (all `u32`), then the key and the value. Version 0 means the row was deleted.

## `.vst`: sorted rows

Rows are sorted by key and grouped into blocks of about 16 KiB. All rows in a file have the same schema version.

```text
block 1 | block 2 | ... | block index | footer
```

| Part | Contents |
| --- | --- |
| Block | row count and key length (both `u32`), the keys, one entry per row, then the values. An entry is a deleted flag (1 byte) and where the row's value ends (`u32`). |
| Block index | schema version (`u32`), one entry per block, then the first key of every block. An entry is the block's position (`u64`), length (`u32`) and checksum (`u32`). |
| Footer | 32 bytes: the block index's position (`u64`), length (`u32`) and checksum (`u32`), the number of blocks (`u32`) and rows (`u64`), then the marker `TVDB` |

Keys are stored by column: all values of the first key column, then all of the second, and so on. A `string` or `bytes` column starts with the end position (`u32`) of each value.

In a table's files, the key is the primary key and the value is the rest of the row. In an index's files, the key is the indexed columns and then the primary key, and the value is empty. A nullable column in an index has a `bool` before it that says whether there is a value. A text index has one key per word: the word, then the primary key.

## Rows

A row's value, and each key in the `.wal`, is laid out like this:

1. One bit per column, set if the value is null, rounded up to whole bytes. It is left out if no column is nullable.
2. The fixed-size values, in column order. A null takes up the same space.
3. For each `string` or `bytes` column, where its data ends (`u32`).
4. The data of those columns, one after another.

| Type | Stored as |
| --- | --- |
| `bool` | 1 byte |
| Whole numbers and floats | their own size |
| `decimal(p,s)` | 16 bytes: the number without its decimal point |
| `date` | 4 bytes, signed: days since 1970-01-01, negative before it |
| `time` | 8 bytes: microseconds since midnight |
| `timestamp` | 8 bytes, signed: microseconds since 1970-01-01 UTC, negative before it |
| `string` | UTF-8 |
| `string` with a mask | 8 bytes: only the number |

Computed columns aren't stored, except in an index that uses them.

The `key` column of `catalog.user_grants` and `catalog.group_grants` holds the primary key of the shared row in this same layout. It is empty when the grant covers the whole table.
