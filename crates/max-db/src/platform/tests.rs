use sqlx::SqlitePool;

use super::*;

#[sqlx::test]
async fn an_account_is_created_once(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let first = account(&mut conn, Platform::Qq, "10001", "小明").await?;
    let again = account(&mut conn, Platform::Qq, "10001", "小明改了名").await?;
    assert_eq!(first, again);
    let elsewhere = account(&mut conn, Platform::Discord, "10001", "小明").await?;
    assert_ne!(first.principal, elsewhere.principal);
    let name = sqlx::query_scalar!(
        "select display_name from principals where id = $1",
        first.principal.get()
    )
    .fetch_one(&mut *conn)
    .await?;
    assert_eq!(name, "小明");
    Ok(())
}

#[sqlx::test]
async fn an_endpoint_brings_its_conversation(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let me = account(&mut conn, Platform::Qq, "20000", "Max")
        .await?
        .identity;
    let group = ConversationKind::Group;
    let first = endpoint(
        &mut conn,
        Platform::Qq,
        "group:30001",
        me,
        group,
        Some("测试群"),
    )
    .await?;
    let again = endpoint(&mut conn, Platform::Qq, "group:30001", me, group, None).await?;
    assert_eq!(first, again);
    let direct = ConversationKind::Direct;
    let other = endpoint(&mut conn, Platform::Qq, "private:10001", me, direct, None).await?;
    assert_ne!(first.conversation, other.conversation);
    Ok(())
}

#[sqlx::test]
async fn a_merged_account_speaks_for_its_owner(pool: SqlitePool) -> sqlx::Result<()> {
    let mut conn = pool.acquire().await?;
    let owner = account(&mut conn, Platform::Qq, "USER_OPENID", "hank").await?;
    let member = account(&mut conn, Platform::Qq, "MEMBER_OPENID", "hank").await?;
    merge(&mut conn, member.principal, owner.principal).await?;
    merge(&mut conn, owner.principal, owner.principal).await?;
    let again = account(&mut conn, Platform::Qq, "MEMBER_OPENID", "hank").await?;
    assert_eq!(again.principal, owner.principal);
    assert_eq!(again.identity, member.identity);
    let native = native_user_id(&mut conn, member.identity).await?;
    assert_eq!(native.as_deref(), Some("MEMBER_OPENID"));
    let people = principals(&mut conn, &[owner.identity, member.identity]).await?;
    let both = [
        (owner.identity, owner.principal),
        (member.identity, owner.principal),
    ];
    assert_eq!(people, both.into());
    // The owner is merged in turn, and the member's account follows it.
    let elsewhere = account(&mut conn, Platform::Discord, "3001", "hank").await?;
    merge(&mut conn, owner.principal, elsewhere.principal).await?;
    merge(&mut conn, elsewhere.principal, member.principal).await?;
    let again = account(&mut conn, Platform::Qq, "MEMBER_OPENID", "hank").await?;
    assert_eq!(again.principal, elsewhere.principal);
    Ok(())
}

#[sqlx::test]
async fn a_conversation_knows_only_who_it_saw(pool: SqlitePool) -> sqlx::Result<()> {
    use crate::testing::{commit, group, said, sender};
    let mut conn = pool.acquire().await?;
    let here = group(&mut conn, "group:30001").await?;
    let there = group(&mut conn, "group:30002").await?;
    let xiaohong = account(&mut conn, Platform::Qq, "10002", "小红").await?;
    let hello = said("在吗");
    commit(
        &mut conn,
        &there,
        &sender(xiaohong, "小红", None),
        &hello,
        1,
    )
    .await?;
    commit(
        &mut conn,
        &here,
        &sender(here.xiaoming, "小明", None),
        &hello,
        2,
    )
    .await?;
    // Max's own account is known before it said anything.
    let asked = [here.max.identity, here.xiaoming.identity, xiaohong.identity];
    let people = principals_in(&mut conn, here.endpoint.conversation, &asked).await?;
    let seen: Vec<IdentityId> = people.into_keys().collect();
    assert_eq!(seen, [here.max.identity, here.xiaoming.identity]);
    let asked = [here.xiaoming.principal, xiaohong.principal];
    let names = async |conn: &mut Conn, conversation| {
        let known = roster(conn, conversation, &asked).await?;
        Ok::<_, sqlx::Error>(
            known
                .into_iter()
                .map(|known| known.name)
                .collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        names(&mut conn, here.endpoint.conversation).await?,
        ["小明"]
    );
    assert_eq!(
        names(&mut conn, there.endpoint.conversation).await?,
        ["小红"]
    );
    Ok(())
}
