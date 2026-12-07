USE RanWeb;
GO

SET ANSI_NULLS ON
GO
SET QUOTED_IDENTIFIER ON
GO

CREATE OR ALTER PROCEDURE [dbo].[sp_QuickPayAttachCheckout]
    @TransactionID UNIQUEIDENTIFIER,
    @CheckoutID NVARCHAR(80),
    @LiveMode BIT
AS
BEGIN
    SET NOCOUNT ON;
    SET XACT_ABORT ON;

    -- trg_AddWebPoints is on WebTransaction: OUTPUT must go INTO a table variable,
    -- and @@ROWCOUNT is not reliable after the trigger runs.
    DECLARE @t TABLE (TransactionID UNIQUEIDENTIFIER);

    -- A checkout id already bound to another row raises a unique-index violation (2601)
    UPDATE dbo.WebTransaction
    SET ProviderCheckoutID = @CheckoutID,
        ProviderLiveMode = @LiveMode,
        UpdatedAt = GETDATE()
    OUTPUT inserted.TransactionID INTO @t
    WHERE TransactionID = @TransactionID
      AND TransactionType = 5
      AND TransactionStatus = 0
      AND ProviderCheckoutID IS NULL;

    SELECT CAST(COUNT(*) AS INT) AS AffectedRows FROM @t;
END
GO
