-- Season charts read every observation of a few guilds. With the values in the index they no
-- longer visit the table, whose rows for one guild lie scattered over the whole season.
CREATE INDEX IF NOT EXISTS idx_season_guild_obs_guild_values
    ON season_guild_observations (guild_name, observed_at DESC)
    INCLUDE (season_id, season_rating, territory_count);

DROP INDEX idx_season_guild_obs_guild_observed_desc;
