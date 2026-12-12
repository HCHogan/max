-- The rows imported from the bots before this one hold two kinds of node
-- nothing writes: a forwarded bundle and a segment no normalizer knew. Each
-- becomes the text it was read as, which the row's `text` already has.
-- An emote loses the platform it named: nothing reads it.
update messages
set nodes = (
    select json_group_array(json(
        case node.value ->> 'type'
            when 'forward' then json_object(
                'type', 'text',
                'text', case
                    when node.value ->> 'count' is null then '[forward]'
                    else '[forward: ' || (node.value ->> 'count') || ' 条]'
                end
            )
            when 'unsupported' then json_object(
                'type', 'text',
                'text', '[' || (node.value ->> 'description') || ']'
            )
            when 'emote' then json_remove(node.value, '$.platform')
            else node.value
        end
    ))
    from (select key, value from json_each(messages.nodes) order by key) node
)
where nodes like '%"type":"forward"%'
   or nodes like '%"type":"unsupported"%'
   or (nodes like '%"type":"emote"%' and nodes like '%"platform"%');
