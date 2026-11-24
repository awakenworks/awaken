-- Sparse references to the exact Session context observed by a claimed commit.
CREATE TABLE {prefix}_session_execution_segment (
    scope_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    thread_id TEXT NOT NULL,
    run_id TEXT NOT NULL,
    commit_sequence BIGINT NOT NULL REFERENCES {prefix}_commit(sequence),
    data JSONB NOT NULL,
    PRIMARY KEY (scope_id, session_id, thread_id, run_id, commit_sequence)
);
