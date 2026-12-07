USE [RanWeb]
GO

-- Added 07 Dec 2026, Schmitt
-- QuickPay Gateway: webhook event deduplication and audit (deploy order 2 of 10)
-- Stores no request body and no payer data

IF OBJECT_ID(N'dbo.QuickPayWebhookEvent', N'U') IS NULL
CREATE TABLE [dbo].[QuickPayWebhookEvent] (
    [EventID]          NVARCHAR(80)     NOT NULL,
    [EventType]        NVARCHAR(80)     NOT NULL,
    [CheckoutID]       NVARCHAR(80)     NULL,
    [TransactionID]    UNIQUEIDENTIFIER NULL,
    [Outcome]          NVARCHAR(50)     NOT NULL,
    [ReceivedAt]       DATETIME         NOT NULL DEFAULT GETDATE(),
    CONSTRAINT PK_QuickPayWebhookEvent PRIMARY KEY ([EventID])
);
GO

IF NOT EXISTS (
    SELECT 1 FROM sys.indexes
    WHERE name = N'IX_QuickPayWebhookEvent_CheckoutID'
      AND object_id = OBJECT_ID(N'dbo.QuickPayWebhookEvent')
)
    CREATE NONCLUSTERED INDEX IX_QuickPayWebhookEvent_CheckoutID
        ON [dbo].[QuickPayWebhookEvent] ([CheckoutID]);
GO
