USE [RanWeb]
GO

-- Added 07 Dec 2026, Schmitt
-- QuickPay Gateway: bind a QuickPay checkout to a type-5 WebTransaction (deploy order 1 of 10)

IF COL_LENGTH('dbo.WebTransaction', 'ProviderCheckoutID') IS NULL
    ALTER TABLE dbo.WebTransaction ADD ProviderCheckoutID NVARCHAR(80) NULL;
GO

IF COL_LENGTH('dbo.WebTransaction', 'ProviderLiveMode') IS NULL
    ALTER TABLE dbo.WebTransaction ADD ProviderLiveMode BIT NULL;
GO

IF COL_LENGTH('dbo.WebTransaction', 'ProviderCheckedAt') IS NULL
    ALTER TABLE dbo.WebTransaction ADD ProviderCheckedAt DATETIME NULL;
GO

-- Filtered indexes require these session settings at creation time
SET ANSI_NULLS, QUOTED_IDENTIFIER, ANSI_PADDING, ANSI_WARNINGS, ARITHABORT, CONCAT_NULL_YIELDS_NULL ON;
SET NUMERIC_ROUNDABORT OFF;
GO

IF NOT EXISTS (
    SELECT 1 FROM sys.indexes
    WHERE name = N'UX_WebTransaction_ProviderCheckoutID'
      AND object_id = OBJECT_ID(N'dbo.WebTransaction')
)
    CREATE UNIQUE NONCLUSTERED INDEX UX_WebTransaction_ProviderCheckoutID
        ON dbo.WebTransaction (ProviderCheckoutID)
        WHERE ProviderCheckoutID IS NOT NULL;
GO
