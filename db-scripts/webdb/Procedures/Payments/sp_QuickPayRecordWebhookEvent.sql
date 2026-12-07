USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayRecordWebhookEvent]
    @EventID NVARCHAR(80),
    @EventType NVARCHAR(80),
    @CheckoutID NVARCHAR(80) = NULL,
    @TransactionID UNIQUEIDENTIFIER = NULL,
    @Outcome NVARCHAR(50) = N'processing'
AS
BEGIN
    SET NOCOUNT ON;
    SET XACT_ABORT ON;

    DECLARE @Dup BIT = 0;

    BEGIN TRY
        BEGIN TRANSACTION;

        -- UPDLOCK + HOLDLOCK serializes concurrent deliveries of the same event
        IF EXISTS (
            SELECT 1 FROM dbo.QuickPayWebhookEvent WITH (UPDLOCK, HOLDLOCK)
            WHERE EventID = @EventID
        )
        BEGIN
            -- A previous delivery that ended in 'failed' is reclaimed so the retry is processed
            UPDATE dbo.QuickPayWebhookEvent
            SET Outcome = @Outcome
            WHERE EventID = @EventID
              AND Outcome = N'failed';

            SET @Dup = CASE WHEN @@ROWCOUNT = 1 THEN 0 ELSE 1 END;
        END
        ELSE
        BEGIN
            INSERT INTO dbo.QuickPayWebhookEvent (EventID, EventType, CheckoutID, TransactionID, Outcome)
            VALUES (@EventID, @EventType, @CheckoutID, @TransactionID, @Outcome);

            SET @Dup = 0;
        END

        COMMIT TRANSACTION;
    END TRY
    BEGIN CATCH
        IF @@TRANCOUNT > 0
            ROLLBACK TRANSACTION;

        IF ERROR_NUMBER() IN (2627, 2601)
            SET @Dup = 1;
        ELSE
            THROW;
    END CATCH

    SELECT CAST(@Dup AS BIT) AS Duplicate;
END
GO
