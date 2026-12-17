CREATE TABLE task_chunk_map (
    task_id     TEXT    NOT NULL,
    chunk_index INTEGER NOT NULL,
    file_index  INTEGER NOT NULL,
    offset      INTEGER NOT NULL,
    length      INTEGER NOT NULL,
    PRIMARY KEY (task_id, chunk_index),
    UNIQUE (task_id, file_index, offset)
);
