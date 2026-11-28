// @generated automatically by Diesel CLI.

diesel::table! {
    agent_credential (id) {
        id -> Uuid,
        host_id -> Uuid,
        token_hash -> Text,
        host_pubkey -> Text,
        issued_at -> Timestamptz,
        revoked_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    agent_enrollment (id) {
        id -> Uuid,
        host_id -> Uuid,
        token_hash -> Text,
        expires_at -> Timestamptz,
        consumed_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    binding_event_cursor (session_id, plugin_type) {
        session_id -> Uuid,
        plugin_type -> Text,
        run_id -> Uuid,
        seq -> Int8,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    binding_record (project_id, plugin_type, key) {
        project_id -> Uuid,
        plugin_type -> Text,
        key -> Text,
        value -> Bytea,
        version -> Int8,
        size -> Int8,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    binding_session (session_id) {
        session_id -> Uuid,
        project_id -> Uuid,
        plugin_type -> Text,
        key -> Text,
        created_at -> Timestamptz,
        released_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    credentials (id) {
        id -> Uuid,
        user_id -> Uuid,
        label -> Text,
        kind -> Text,
        key_ciphertext -> Bytea,
        key_nonce -> Bytea,
        key_version -> Text,
        last_four -> Text,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    models (id) {
        id -> Uuid,
        user_id -> Uuid,
        alias -> Text,
        base_url -> Text,
        wire -> Text,
        wire_id -> Text,
        family -> Nullable<Text>,
        credential_id -> Nullable<Uuid>,
        params -> Jsonb,
        preset_id -> Nullable<Uuid>,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    model_providers (id) {
        id -> Uuid,
        user_id -> Nullable<Uuid>,
        provider_id -> Text,
        name -> Text,
        doc -> Nullable<Text>,
        api -> Nullable<Text>,
        created_at -> Timestamptz,
        npm -> Nullable<Text>,
        env -> Jsonb,
    }
}

diesel::table! {
    model_presets (id) {
        id -> Uuid,
        user_id -> Nullable<Uuid>,
        model_provider_id -> Uuid,
        model_id -> Text,
        name -> Nullable<Text>,
        attachment -> Nullable<Bool>,
        reasoning -> Nullable<Bool>,
        tool_call -> Nullable<Bool>,
        structured_output -> Nullable<Bool>,
        temperature -> Nullable<Bool>,
        release_date -> Nullable<Text>,
        last_updated -> Nullable<Text>,
        open_weights -> Nullable<Bool>,
        created_at -> Timestamptz,
        creator_model_id -> Nullable<Uuid>,
        description -> Nullable<Text>,
        family -> Nullable<Text>,
        knowledge -> Nullable<Text>,
        limits -> Nullable<Jsonb>,
        modalities -> Nullable<Jsonb>,
        cost -> Nullable<Jsonb>,
        reasoning_options -> Nullable<Jsonb>,
        interleaved -> Nullable<Jsonb>,
        status -> Nullable<Text>,
    }
}

diesel::table! {
    model_preset_rebinds (model_id) {
        model_id -> Uuid,
        provider_key -> Text,
        served_id -> Text,
    }
}

diesel::table! {
    creator_models (id) {
        id -> Uuid,
        model_id -> Text,
        creator -> Text,
        name -> Text,
        description -> Nullable<Text>,
        family -> Nullable<Text>,
        attachment -> Bool,
        reasoning -> Bool,
        tool_call -> Bool,
        structured_output -> Nullable<Bool>,
        temperature -> Nullable<Bool>,
        knowledge -> Nullable<Text>,
        release_date -> Nullable<Text>,
        last_updated -> Nullable<Text>,
        open_weights -> Nullable<Bool>,
        limits -> Jsonb,
        modalities -> Jsonb,
        license -> Nullable<Text>,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    host (id) {
        id -> Uuid,
        user_id -> Uuid,
        name -> Text,
        transport -> Text,
        exec_mode -> Text,
        ssh_address -> Nullable<Text>,
        ssh_key_ref -> Nullable<Text>,
        ssh_host_key -> Nullable<Text>,
        docker_endpoint -> Nullable<Text>,
        created_at -> Timestamptz,
        disabled_at -> Nullable<Timestamptz>,
        root_path -> Nullable<Text>,
        preview_network -> Nullable<Text>,
        bind_by_default -> Bool,
    }
}

diesel::table! {
    presentation (id) {
        id -> Uuid,
        session_id -> Uuid,
        environment_label -> Text,
        port -> Int4,
        token -> Text,
        upstream_host_mode -> Text,
        created_at -> Timestamptz,
        revoked_at -> Nullable<Timestamptz>,
    }
}

diesel::table! {
    host_container (id) {
        id -> Uuid,
        host_id -> Uuid,
        container_ref -> Text,
        name -> Nullable<Text>,
        root_path -> Text,
        created_at -> Timestamptz,
        unregistered_at -> Nullable<Timestamptz>,
        managed_at -> Nullable<Timestamptz>,
        user_id -> Uuid,
        bind_by_default -> Bool,
        image -> Nullable<Text>,
    }
}

diesel::table! {
    host_probe (id) {
        id -> Uuid,
        host_id -> Uuid,
        container_id -> Nullable<Uuid>,
        probed_at -> Timestamptz,
        ok -> Bool,
        error -> Nullable<Text>,
        os -> Nullable<Text>,
        arch -> Nullable<Text>,
        shell -> Nullable<Text>,
        tools -> Nullable<Jsonb>,
        root_path -> Nullable<Text>,
        home -> Nullable<Text>,
    }
}

diesel::table! {
    blob (digest) {
        digest -> Bytea,
        data -> Nullable<Bytea>,
        storage_path -> Nullable<Text>,
        byte_length -> Int8,
        refcount -> Int8,
        created_at -> Int8,
    }
}

diesel::table! {
    exchange (id) {
        id -> Uuid,
        run_id -> Uuid,
        request_blob_digest -> Bytea,
        provider_events_digest -> Nullable<Bytea>,
        canonical_blob_digest -> Nullable<Bytea>,
        usage -> Nullable<Jsonb>,
        outcome -> Nullable<Jsonb>,
        expected_cache_tokens -> Int8,
        actual_cache_tokens -> Nullable<Int8>,
        started_at -> Int8,
        completed_at -> Nullable<Int8>,
        timing -> Nullable<Jsonb>,
    }
}

diesel::table! {
    run (id) {
        id -> Uuid,
        thread_id -> Uuid,
        created_at -> Int8,
        completed_at -> Nullable<Int8>,
    }
}

diesel::table! {
    session (id) {
        id -> Uuid,
        workspace_id -> Uuid,
        title -> Nullable<Text>,
        created_at -> Int8,
        closed_at -> Nullable<Int8>,
        model_alias -> Nullable<Text>,
        thinking_effort -> Nullable<Text>,
        project_id -> Nullable<Uuid>,
        plugin_snapshot -> Nullable<Jsonb>,
        parent_session_id -> Nullable<Uuid>,
        spawned_by_run_id -> Nullable<Uuid>,
        agent_type -> Nullable<Text>,
        agent_name -> Nullable<Text>,
        agent_listing -> Nullable<Text>,
        agent_plugins -> Nullable<Array<Text>>,
    }
}

diesel::table! {
    project (id) {
        id -> Uuid,
        owner_id -> Uuid,
        name -> Text,
        description -> Text,
        rev -> Int8,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
        max_agent_runs -> Nullable<Int4>,
        max_session_agents -> Nullable<Int4>,
        managed_by_client -> Nullable<Text>,
        retired_at -> Nullable<Timestamptz>,
        last_used_at -> Timestamptz,
    }
}

diesel::table! {
    project_agent (id) {
        id -> Uuid,
        project_id -> Uuid,
        name -> Text,
        description -> Text,
        prompt -> Text,
        model_alias -> Nullable<Text>,
        plugins -> Nullable<Array<Text>>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    project_binding (project_id, plugin_type) {
        project_id -> Uuid,
        plugin_type -> Text,
        version -> Text,
        config_version -> Int4,
        config -> Jsonb,
        enabled -> Bool,
        created_at -> Timestamptz,
        model_alias -> Nullable<Text>,
        thinking_effort -> Nullable<Text>,
        max_sessions -> Nullable<Int4>,
        max_runs -> Nullable<Int4>,
        messages_per_minute -> Nullable<Int4>,
        session_plugins -> Nullable<Array<Text>>,
    }
}

diesel::table! {
    session_environment (session_id, label) {
        session_id -> Uuid,
        label -> Text,
        host_id -> Uuid,
        container_id -> Nullable<Uuid>,
        added_at -> Int8,
        removed_at -> Nullable<Int8>,
    }
}

diesel::table! {
    session_inbox (id) {
        id -> Int8,
        session_id -> Uuid,
        content -> Text,
        created_at -> Timestamptz,
        origin -> Jsonb,
    }
}

diesel::table! {
    session_inbox_dedupe (session_id, scope, dedupe_id) {
        session_id -> Uuid,
        dedupe_id -> Text,
        created_at -> Timestamptz,
        scope -> Text,
    }
}

diesel::table! {
    session_mount (session_id, plugin_id, name) {
        session_id -> Uuid,
        plugin_id -> Text,
        name -> Text,
        read_only -> Bool,
        created_at -> Timestamptz,
    }
}

diesel::table! {
    session_ref (token) {
        token -> Text,
        session_id -> Uuid,
        issued_at -> Int8,
        revoked_at -> Nullable<Int8>,
    }
}

diesel::table! {
    span (id) {
        id -> Uuid,
        exchange_id -> Uuid,
        start_offset -> Int8,
        end_offset -> Int8,
        created_at -> Int8,
    }
}

diesel::table! {
    spine (thread_id, seq) {
        thread_id -> Uuid,
        seq -> Int8,
        exchange_id -> Uuid,
        explicit_commit -> Bool,
        created_at -> Int8,
    }
}

diesel::table! {
    thread (id) {
        id -> Uuid,
        session_id -> Uuid,
        parent_id -> Nullable<Uuid>,
        forked_at_seq -> Nullable<Int4>,
        next_seq -> Int4,
        created_at -> Int8,
    }
}

diesel::table! {
    transcript (id) {
        id -> Uuid,
        run_id -> Uuid,
        seq -> Int8,
        kind -> Text,
        payload -> Jsonb,
        created_at -> Int8,
    }
}

diesel::table! {
    users (id) {
        id -> Uuid,
        identity_id -> Uuid,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::table! {
    workspace (id) {
        id -> Uuid,
        kind -> Text,
        user_id -> Nullable<Uuid>,
        created_at -> Int8,
        project_id -> Nullable<Uuid>,
    }
}

diesel::table! {
    workspace_member (workspace_id, user_id) {
        workspace_id -> Uuid,
        user_id -> Uuid,
        role -> Text,
        joined_at -> Int8,
    }
}

diesel::table! {
    mcp_connection (id) {
        id -> Uuid,
        scope -> Text,
        session_id -> Nullable<Uuid>,
        project_id -> Nullable<Uuid>,
        origin -> Text,
        url -> Text,
        token_ciphertext -> Nullable<Bytea>,
        token_nonce -> Nullable<Bytea>,
        tools -> Nullable<Jsonb>,
        created_at -> Timestamptz,
        updated_at -> Timestamptz,
    }
}

diesel::joinable!(agent_credential -> host (host_id));
diesel::joinable!(agent_enrollment -> host (host_id));
diesel::joinable!(binding_event_cursor -> session (session_id));
diesel::joinable!(binding_record -> project (project_id));
diesel::joinable!(binding_session -> session (session_id));
diesel::joinable!(credentials -> users (user_id));
diesel::joinable!(exchange -> run (run_id));
diesel::joinable!(host -> users (user_id));
diesel::joinable!(host_container -> host (host_id));
diesel::joinable!(host_container -> users (user_id));
diesel::joinable!(host_probe -> host (host_id));
diesel::joinable!(host_probe -> host_container (container_id));
diesel::joinable!(models -> users (user_id));
diesel::joinable!(models -> credentials (credential_id));
diesel::joinable!(models -> model_presets (preset_id));
diesel::joinable!(model_presets -> model_providers (model_provider_id));
diesel::joinable!(model_presets -> creator_models (creator_model_id));
diesel::joinable!(model_preset_rebinds -> models (model_id));
diesel::joinable!(model_presets -> users (user_id));
diesel::joinable!(model_providers -> users (user_id));
diesel::joinable!(mcp_connection -> session (session_id));
diesel::joinable!(mcp_connection -> project (project_id));
diesel::joinable!(presentation -> session (session_id));
diesel::joinable!(run -> thread (thread_id));
diesel::joinable!(session -> workspace (workspace_id));
diesel::joinable!(session -> project (project_id));
diesel::joinable!(project -> users (owner_id));
diesel::joinable!(project_agent -> project (project_id));
diesel::joinable!(project_binding -> project (project_id));
diesel::joinable!(session_environment -> session (session_id));
diesel::joinable!(session_environment -> host (host_id));
diesel::joinable!(session_environment -> host_container (container_id));
diesel::joinable!(session_inbox -> session (session_id));
diesel::joinable!(session_inbox_dedupe -> session (session_id));
diesel::joinable!(session_mount -> session (session_id));
diesel::joinable!(session_ref -> session (session_id));
diesel::joinable!(span -> exchange (exchange_id));
diesel::joinable!(spine -> exchange (exchange_id));
diesel::joinable!(spine -> thread (thread_id));
diesel::joinable!(thread -> session (session_id));
diesel::joinable!(transcript -> run (run_id));
diesel::joinable!(workspace -> users (user_id));
diesel::joinable!(workspace_member -> users (user_id));
diesel::joinable!(workspace_member -> workspace (workspace_id));

diesel::allow_tables_to_appear_in_same_query!(
    binding_event_cursor,
    binding_record,
    binding_session,
    agent_credential,
    agent_enrollment,
    blob,
    creator_models,
    credentials,
    exchange,
    host,
    host_container,
    host_probe,
    mcp_connection,
    model_presets,
    model_providers,
    model_preset_rebinds,
    models,
    presentation,
    project,
    project_agent,
    project_binding,
    run,
    session,
    session_environment,
    session_inbox,
    session_inbox_dedupe,
    session_mount,
    session_ref,
    span,
    spine,
    thread,
    transcript,
    users,
    workspace,
    workspace_member,
);
