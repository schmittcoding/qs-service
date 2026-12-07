USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayGetPendingCheckouts]
    @Limit INT,
    @MinAgeSeconds INT
AS
BEGIN
    SET NOCOUNT ON;
    SET XACT_ABORT ON;

    IF @Limit IS NULL OR @Limit < 0
        SET @Limit = 0;

    IF @MinAgeSeconds IS NULL OR @MinAgeSeconds < 0
        SET @MinAgeSeconds = 0;

    DECLARE @picked TABLE (
        TransactionID      UNIQUEIDENTIFIER NOT NULL,
        UserNum            BIGINT           NOT NULL,
        UserName           NVARCHAR(100)    NOT NULL,
        TransactionType    SMALLINT         NOT NULL,
        TransactionPrice   MONEY            NULL,
        TransactionAmount  MONEY            NOT NULL,
        TransactionStatus  SMALLINT         NOT NULL,
        ProviderCheckoutID NVARCHAR(80)     NULL,
        ProviderLiveMode   BIT              NULL
    );

    -- Oldest-checked first (NULL sorts first under ASC). UPDLOCK + READPAST lets
    -- concurrent reconcile runs skip rows another run has already claimed.
    ;WITH c AS (
        SELECT TOP (@Limit)
            TransactionID,
            UserNum,
            UserName,
            TransactionType,
            TransactionPrice,
            TransactionAmount,
            TransactionStatus,
            ProviderCheckoutID,
            ProviderLiveMode,
            ProviderCheckedAt
        FROM dbo.WebTransaction WITH (UPDLOCK, READPAST, ROWLOCK)
        WHERE TransactionType = 5
          AND ProviderCheckoutID IS NOT NULL
          AND TransactionTime >= DATEADD(day, -7, GETDATE())
          AND TransactionTime <= DATEADD(second, -@MinAgeSeconds, GETDATE())
          AND (
                TransactionStatus = 0
                OR (TransactionStatus = 2 AND AdminRemarks = N'QuickPay checkout expired')
              )
        ORDER BY ProviderCheckedAt ASC, TransactionTime ASC
    )
    UPDATE c
    SET ProviderCheckedAt = GETDATE()
    OUTPUT
        inserted.TransactionID,
        inserted.UserNum,
        inserted.UserName,
        inserted.TransactionType,
        inserted.TransactionPrice,
        inserted.TransactionAmount,
        inserted.TransactionStatus,
        inserted.ProviderCheckoutID,
        inserted.ProviderLiveMode
    INTO @picked (
        TransactionID,
        UserNum,
        UserName,
        TransactionType,
        TransactionPrice,
        TransactionAmount,
        TransactionStatus,
        ProviderCheckoutID,
        ProviderLiveMode
    );

    SELECT
        TransactionID,
        UserNum,
        UserName,
        TransactionType,
        TransactionPrice,
        TransactionAmount,
        TransactionStatus,
        ProviderCheckoutID,
        ProviderLiveMode
    FROM @picked;
END
GO
