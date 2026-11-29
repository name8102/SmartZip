INSERT INTO passwords(id,value,source,pinned,disabled,success_count,created_at,updated_at,last_success_at)
SELECT id,value,source,pinned,disabled,success_count,created_at,updated_at,last_success_at FROM old_passwords;

INSERT INTO tasks(id,kind,status,output_path,started_at,finished_at,inputs_json,queue_position,config_snapshot_json,diagnostics)
SELECT t.id,t.kind,
    CASE WHEN t.status='queued_gui' OR
        (t.status='queued' AND t.finished_at IS NULL AND t.config_snapshot_json IS NOT NULL)
        THEN 'queued_gui'
        WHEN t.finished_at IS NULL THEN 'cancelled' ELSE t.status END,
    t.output_path,t.started_at,
    CASE WHEN t.status IN ('queued','queued_gui') THEN t.finished_at ELSE coalesce(t.finished_at,CURRENT_TIMESTAMP) END,
    t.inputs_json,t.queue_position,
    CASE
        WHEN t.status='queued_gui' AND json_valid(t.config_snapshot_json) THEN
            json_remove(t.config_snapshot_json,
                '$.request.resolved.values.extraction.embedded.dominant_min_ratio',
                '$.request.resolved.values.extraction.reuse.skip_completed')
        WHEN t.status='queued' AND json_valid(t.config_snapshot_json) THEN
            json_object('version',1,'request', json_object('operation','Extract',
                'paths',json_extract(t.config_snapshot_json,'$.request.inputs'),
                'settings',json_object('queued_task_id',t.id,
                    'output',json_extract(t.config_snapshot_json,'$.request.output_dir'),
                    'force',json(coalesce(t.config_snapshot_json -> '$.request.force','false'))),
                'resolved',json_object(
                    'values',json_remove(t.config_snapshot_json -> '$.policy',
                        '$.extraction.embedded.dominant_min_ratio','$.extraction.reuse.skip_completed'),
                    'origins',json('{}'),'path',NULL,'diagnostics',json('[]'))))
        ELSE NULL END,
    (SELECT json_group_array(json_object('level',e.level,'event_type',e.event_type,
        'message',e.message,'data_json',e.data_json,'created_at',e.created_at) ORDER BY e.id)
        FROM task_events e WHERE e.task_id=t.id AND e.level IN ('warn','error'))
FROM old_tasks t;

INSERT INTO archive_results(id,task_id,input_path,sample_hash,file_size,offset,output_path,has_password,password_id,status,reason,encoding,encoding_corrected,damaged_volumes_json,created_at,test_report_json)
SELECT id,task_id,input_path,sample_hash,file_size,offset,output_path,has_password,password_id,status,reason,encoding,
    encoding_corrected,damaged_volumes_json,created_at,test_report_json
FROM file_extractions WHERE status NOT IN ('pending','running','queued','waiting_resources','waiting_user');

INSERT INTO known_archives(sample_hash,size,confirmed_encoding)
SELECT sample_hash,size,confirmed_encoding FROM known_files;

INSERT INTO known_archives(sample_hash,size,last_success_at,output_path)
SELECT sample_hash,file_size,created_at,output_path
FROM (SELECT sample_hash,file_size,created_at,output_path,
    row_number() OVER (PARTITION BY sample_hash,file_size ORDER BY created_at DESC,id DESC) AS rank
    FROM archive_results WHERE status='extracted' AND sample_hash IS NOT NULL AND file_size IS NOT NULL)
WHERE rank=1
ON CONFLICT(sample_hash,size) DO UPDATE SET last_success_at=excluded.last_success_at,
    output_path=excluded.output_path;

INSERT OR IGNORE INTO archive_passwords
SELECT sample_hash,size,password_id FROM known_files WHERE password_id IS NOT NULL
UNION
SELECT a.sample_hash,a.file_size,a.password_id FROM archive_results a
JOIN known_archives k ON k.sample_hash=a.sample_hash AND k.size=a.file_size
WHERE a.status='extracted' AND a.password_id IS NOT NULL;

DROP TABLE task_events;
DROP TABLE file_extractions;
DROP TABLE known_files;
DROP TABLE execution_owner;
DROP TABLE old_tasks;
DROP TABLE old_passwords;
